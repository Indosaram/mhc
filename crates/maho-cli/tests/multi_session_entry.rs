//! The multi-session RPC entry (senpi `main.ts` `appMode === "rpc" && parsed.multiSession`): the
//! CLI configuration it is built from, the per-open profile mapping the host factory applies, and
//! the shared host the entry actually serves.
use maho_cli::cli::args::{Args, Mode};
use maho_cli::cli::host_runtime::{
    CliRuntimeConfiguration, host_listen_address, open_profile_session_manager,
};
#[cfg(any(unix, windows))]
use maho_cli::cli::host_runtime::{create_configured_host_core, create_host_core};
use maho_core::agent_session_runtime::AgentSessionLaunchProfile;
use maho_core::project_trust::AppMode;
#[cfg(any(unix, windows))]
use maho_rpc::host_watchdog::HostWatchdogConfig;
#[cfg(any(unix, windows))]
use maho_rpc::multi_session_host::{
    HostCore, HostShutdownSignals, run_multi_session_host_with_signals_and_ready,
};
use maho_rpc::session_registry::RpcSessionLaunchProfile;
#[cfg(any(unix, windows))]
use std::path::PathBuf;
#[cfg(any(unix, windows))]
use std::time::Duration;

fn rpc_config(cwd: &str, agent_dir: &str) -> CliRuntimeConfiguration {
    CliRuntimeConfiguration {
        cwd: cwd.to_owned(),
        agent_dir: agent_dir.to_owned(),
        app_mode: AppMode::Rpc,
        ..Default::default()
    }
}

fn launch_profile(cwd: &str) -> AgentSessionLaunchProfile {
    AgentSessionLaunchProfile {
        cwd: cwd.to_owned(),
        permission_preset: None,
        creation_model: None,
        initial_thinking_level: None,
        auto_title: None,
        prompt_size_inventory: None,
    }
}

#[test]
fn multi_session_rpc_arguments_build_an_rpc_configuration() {
    let parsed = Args {
        mode: Some(Mode::Rpc),
        multi_session: true,
        listen: Some("unix:///tmp/host.sock".to_owned()),
        ..Default::default()
    };
    let config =
        CliRuntimeConfiguration::from_parsed(&parsed, "/tmp/project", "/tmp/agent", AppMode::Rpc);
    assert_eq!(config.app_mode, AppMode::Rpc);
    assert_eq!(config.cwd, "/tmp/project");
    assert_eq!(config.agent_dir, "/tmp/agent");
    assert!(parsed.multi_session);
    assert_eq!(parsed.listen.as_deref(), Some("unix:///tmp/host.sock"));
}

#[test]
fn a_headless_host_listens_on_its_own_socket_unless_the_command_line_names_an_address() {
    let agent = std::path::Path::new("agent");
    let address = |headless: bool, listen: Option<&str>| {
        let parsed = Args {
            headless,
            listen: listen.map(str::to_owned),
            ..Default::default()
        };
        host_listen_address(&parsed, &agent.to_string_lossy())
    };
    let default = format!(
        "unix://{}",
        agent.join("rpc").join("headless.sock").display()
    );
    assert_eq!(address(true, None), Some(default));
    for explicit in ["unix:///tmp/own.sock", "stdio://"] {
        assert_eq!(address(true, Some(explicit)).as_deref(), Some(explicit));
    }
    assert_eq!(address(false, None), None);
}

#[test]
fn models_narrowing_patterns_reach_the_rpc_configuration() {
    let parsed = Args {
        models: Some(vec!["faux/*".to_owned(), "anthropic/*:high".to_owned()]),
        ..Default::default()
    };
    let config =
        CliRuntimeConfiguration::from_parsed(&parsed, "/tmp/project", "/tmp/agent", AppMode::Rpc);
    assert_eq!(
        config.models,
        ["faux/*".to_owned(), "anthropic/*:high".to_owned()]
    );
    assert!(CliRuntimeConfiguration::default().models.is_empty());
}

#[test]
fn a_profile_session_path_and_durable_id_reach_the_session_manager() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_string_lossy().into_owned();
    let sessions = temp.path().join("sessions").to_string_lossy().into_owned();
    let mut config = rpc_config(&cwd, &cwd);
    config.session_dir = Some(sessions);
    let profile = RpcSessionLaunchProfile {
        runtime: launch_profile(&cwd),
        session_path: None,
        durable_session_id: Some("durable-session-1".to_owned()),
        session_kind: None,
        session_context: None,
        attended: None,
        ..Default::default()
    };
    let manager = open_profile_session_manager(&config, &profile).expect("profile session");
    assert_eq!(manager.cwd(), cwd.as_str());
    assert_eq!(manager.session_id(), "durable-session-1");
}

#[test]
fn a_profile_session_path_opens_that_session_with_the_profile_cwd() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_string_lossy().into_owned();
    let sessions = temp.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let file = sessions.join("2026-01-01T00-00-00-000Z_path-session.jsonl");
    std::fs::write(
        &file,
        format!("{}\n", serde_json::json!({"type":"session","version":3,"id":"path-session","timestamp":"2026-01-01T00:00:00.000Z","cwd":cwd})),
    )
    .unwrap();
    let mut config = rpc_config(&cwd, &cwd);
    config.session_dir = Some(sessions.to_string_lossy().into_owned());
    let profile = RpcSessionLaunchProfile {
        runtime: launch_profile(&cwd),
        session_path: Some(file.to_string_lossy().into_owned()),
        durable_session_id: None,
        session_kind: None,
        session_context: None,
        attended: None,
        ..Default::default()
    };
    let manager = open_profile_session_manager(&config, &profile).expect("profile session");
    assert_eq!(manager.session_id(), "path-session");
    assert_eq!(manager.cwd(), cwd.as_str());
}

/// Whether this process is the one that runs `test`. The first call re-runs `test` alone in a child process and checks
/// its exit code: a test runner may itself be a supervised host, whose private bootstrap must not reach a host under
/// test, and that host may set process-wide state or end its process. `dir` is the folder both processes work in.
#[cfg(any(unix, windows))]
async fn runs_isolated(test: &str, dir: &std::path::Path, exit_code: i32) -> bool {
    if std::env::var_os(ISOLATED_DIR).is_some() {
        return true;
    }
    let mut command = tokio::process::Command::new(std::env::current_exe().expect("test binary"));
    command
        .args([
            "--exact",
            &format!("multi_session_entry::{test}"),
            "--nocapture",
        ])
        .env(ISOLATED_DIR, dir)
        // A session the child opens reads and writes nothing of the user's, and the host's stdin is at its end.
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .env("PI_OFFLINE", "1")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        // An inherited agent folder would win over the one below `HOME`.
        if name.starts_with("SENPI_RPC_") || name.ends_with("_CODING_AGENT_DIR") {
            command.env_remove(key);
        }
    }
    let output = tokio::time::timeout(Duration::from_secs(180), command.output())
        .await
        .expect("isolated host test completed")
        .expect("spawn isolated host test");
    assert_eq!(
        output.status.code(),
        Some(exit_code),
        "isolated host test failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}
#[cfg(any(unix, windows))]
const ISOLATED_DIR: &str = "MHC_TEST_ISOLATED_MULTI_SESSION_HOST";

/// The folder [`runs_isolated`] handed to the child process.
#[cfg(any(unix, windows))]
fn isolated_dir() -> PathBuf {
    std::env::var_os(ISOLATED_DIR)
        .expect("isolated test folder")
        .into()
}

/// Starts a CLI-built host on `listen` whose agent folder is `agent_dir`; answers once it listens.
#[cfg(any(unix, windows))]
async fn start_host(
    agent_dir: &std::path::Path,
    listen: &str,
    watchdog: Option<HostWatchdogConfig>,
) -> tokio::task::JoinHandle<std::io::Result<()>> {
    let cwd = agent_dir.to_string_lossy().into_owned();
    let core = create_host_core(rpc_config(&cwd, &cwd), &cwd, Some(listen)).expect("host core");
    let signals = HostShutdownSignals {
        // A watched host ends by its watchdog alone.
        empty_exit_ms: watchdog.is_none().then_some(2_000.0),
        watchdog,
    };
    serve(core, listen, signals).await
}

/// Serves `core` on `listen`; answers once it listens.
#[cfg(any(unix, windows))]
async fn serve(
    core: std::sync::Arc<HostCore>,
    listen: &str,
    signals: HostShutdownSignals,
) -> tokio::task::JoinHandle<std::io::Result<()>> {
    let (ready, listening) = tokio::sync::oneshot::channel();
    let served = tokio::spawn(run_multi_session_host_with_signals_and_ready(
        core,
        Some(listen.to_owned()),
        signals,
        ready,
    ));
    // Host startup hashes this test executable, which can be large on debug builds.
    let listening = tokio::time::timeout(Duration::from_secs(120), listening)
        .await
        .expect("host started listening");
    if listening.is_err() {
        panic!("host exited before listening: {:?}", served.await);
    }
    served
}

#[cfg(any(unix, windows))]
async fn exited(served: tokio::task::JoinHandle<std::io::Result<()>>) -> std::io::Result<()> {
    tokio::time::timeout(Duration::from_secs(20), served)
        .await
        .expect("the host exited")
        .expect("the host did not panic")
}

/// Unix sockets, and on Windows the named pipe the logical path resolves to (`run_socket_host`). `unix://` alone names
/// the default socket of the agent folder.
#[cfg(any(unix, windows))]
#[tokio::test]
async fn a_cli_built_host_answers_the_protocol_and_exits_on_its_empty_window() {
    let temp = tempfile::tempdir().unwrap();
    if !runs_isolated(
        "a_cli_built_host_answers_the_protocol_and_exits_on_its_empty_window",
        temp.path(),
        0,
    )
    .await
    {
        return;
    }
    let dir = isolated_dir();
    let explicit = dir.join("rpc.sock").to_string_lossy().into_owned();
    let default = dir.join("rpc").join("rpc.sock");
    let default = default.to_string_lossy().into_owned();
    for (listen, socket) in [(explicit.as_str(), &explicit), ("unix://", &default)] {
        let served = start_host(&dir, listen, None).await;
        let protocol = maho_rpc::host_probe::with_rpc_key_root(
            dir.clone(),
            maho_rpc::host_probe::probe_protocol_info(socket, 2_000),
        )
        .await
        .expect("the CLI-built host answered the protocol probe");
        assert_eq!(protocol.protocol_version, 1.0);
        assert!(!protocol.server_version.is_empty());
        let record = maho_rpc::host_daemon_paths::create_host_daemon_paths(socket, &dir);
        assert!(record.endpoint_file.exists(), "status and gc can find it");
        assert!(exited(served).await.is_ok());
        assert!(
            !std::path::Path::new(socket).exists(),
            "the host removes the endpoint it bound"
        );
    }
}

/// The host `mhc --headless` builds for the agent folder `dir`, and the address it serves.
#[cfg(any(unix, windows))]
fn headless_core(dir: &std::path::Path) -> (std::sync::Arc<HostCore>, String) {
    let cwd = dir.to_string_lossy().into_owned();
    let parsed = Args {
        mode: Some(Mode::Rpc),
        multi_session: true,
        headless: true,
        no_extensions: true,
        ..Default::default()
    };
    let listen = host_listen_address(&parsed, &cwd).expect("a headless host has an address");
    let config = CliRuntimeConfiguration::from_parsed(&parsed, &cwd, &cwd, AppMode::Rpc);
    let core =
        create_configured_host_core(&parsed, config, &cwd, Some(&listen)).expect("headless core");
    (core, listen)
}

/// Sends `commands` over one connection to the host of the agent folder `dir` and hangs up; answers their responses.
#[cfg(any(unix, windows))]
async fn converse(
    dir: &std::path::Path,
    socket: &std::path::Path,
    commands: &[serde_json::Value],
) -> Vec<serde_json::Value> {
    #[cfg(unix)]
    let mut client = maho_rpc::host_probe::with_rpc_key_root(
        dir.to_path_buf(),
        maho_rpc::host_probe::authenticated_host_socket(
            &socket.to_string_lossy(),
            &serde_json::json!({}),
            120_000,
            None,
        ),
    )
    .await
    .expect("connect to the host")
    .0;
    #[cfg(windows)]
    let mut client = {
        // The secret beside the logical path authenticates a pipe client.
        let _ = dir;
        maho_rpc::rpc_client::RpcSocketClient::connect(socket)
            .await
            .expect("connect to the host")
    };
    let mut answers = Vec::new();
    for command in commands {
        #[cfg(unix)]
        let answer = client.request(command.clone()).await;
        #[cfg(windows)]
        let answer = client.request(command.clone(), false, |_| {}, |_| {}).await;
        let answer = answer.expect("the host answered");
        assert_eq!(answer["success"], true, "{answer}");
        answers.push(answer);
    }
    answers
}

/// The child's stdin is at its end, as in `mhc --headless </dev/null`.
#[cfg(any(unix, windows))]
#[tokio::test]
async fn a_headless_host_serves_its_default_socket_and_keeps_a_session_whose_client_left() {
    let temp = tempfile::tempdir().unwrap();
    if !runs_isolated(
        "a_headless_host_serves_its_default_socket_and_keeps_a_session_whose_client_left",
        temp.path(),
        0,
    )
    .await
    {
        return;
    }
    let dir = isolated_dir();
    let (core, listen) = headless_core(&dir);
    let served = serve(core, &listen, HostShutdownSignals::default()).await;
    let socket = dir.join("rpc").join("headless.sock");
    let cwd = dir.to_string_lossy();
    let answers = converse(
        &dir,
        &socket,
        &[
            serde_json::json!({"type":"open_session","cwd":cwd}),
            serde_json::json!({"type":"open_session","cwd":cwd,"retain_on_disconnect":false}),
            // Answered once the sessions of this connection are released.
            serde_json::json!({"type":"detach_connection"}),
        ],
    )
    .await;
    let listed = converse(
        &dir,
        &socket,
        &[serde_json::json!({"type":"list_sessions","include_workers":true})],
    )
    .await;
    let rows = listed[0]["data"]["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "only the declined session ended: {listed:?}");
    assert_eq!(rows[0]["sessionId"], answers[0]["data"]["sessionId"]);
    assert_eq!(rows[0]["attachments"], 0);
    assert!(!served.is_finished());
    served.abort();
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn a_headless_host_outlives_the_empty_window() {
    let temp = tempfile::tempdir().unwrap();
    if !runs_isolated("a_headless_host_outlives_the_empty_window", temp.path(), 0).await {
        return;
    }
    let dir = isolated_dir();
    let (core, listen) = headless_core(&dir);
    let signals = HostShutdownSignals {
        watchdog: None,
        empty_exit_ms: Some(100.0),
    };
    let headless = serve(core, &listen, signals).await;
    // A host its clients own, started later and with a longer window, tells when the first one's is over.
    let other = dir.join("other.sock").to_string_lossy().into_owned();
    let client_owned = start_host(&dir, &other, None).await;
    assert!(exited(client_owned).await.is_ok());
    assert!(!headless.is_finished(), "the host left for being empty");
    converse(
        &dir,
        &dir.join("rpc").join("headless.sock"),
        &[serde_json::json!({"type":"list_sessions"})],
    )
    .await;
    headless.abort();
}

/// The real command line. Windows publishes no file once its pipe listens, so there the hosts above stand for it.
#[cfg(unix)]
#[tokio::test]
async fn the_headless_command_answers_on_its_socket_after_its_stdin_ended() {
    use maho_cli::utils::fs_watch::{close_watcher, watch_with_error_handler};
    use std::process::Stdio;
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join("agent");
    let rpc = agent.join("rpc");
    std::fs::create_dir_all(&rpc).unwrap();
    std::fs::create_dir_all(home.path().join(".omo")).unwrap();
    std::fs::write(home.path().join(".omo/onboarding-completed"), "{}\n").unwrap();
    // The socket enters the folder once the host listens.
    let (published, mut names) = tokio::sync::mpsc::unbounded_channel();
    let watcher = watch_with_error_handler(
        &rpc,
        move |_, name| {
            let _ = published.send(name);
        },
        || panic!("watch error"),
        false,
    );
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_mhc"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("MAHO_CODING_AGENT_DIR", &agent)
        .current_dir(home.path())
        .args(["--headless", "--offline", "--no-extensions"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("start the headless host");
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            tokio::select! {
                status = child.wait() => panic!("the host ended: {status:?}"),
                name = names.recv() => {
                    if name.expect("the watcher runs").as_deref() == Some("headless.sock") {
                        break;
                    }
                }
            }
        }
    })
    .await
    .expect("the host published its socket");
    close_watcher(watcher);
    converse(
        &agent,
        &rpc.join("headless.sock"),
        &[serde_json::json!({"type":"list_sessions"})],
    )
    .await;
    assert!(child.try_wait().unwrap().is_none(), "the host still runs");
    child.kill().await.unwrap();
}

/// A socket whose host was killed is replaced, and the folder it lies in belongs to the user.
#[cfg(unix)]
#[tokio::test]
async fn a_host_replaces_a_stale_socket_and_keeps_the_mode_of_an_existing_folder() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    if !runs_isolated(
        "a_host_replaces_a_stale_socket_and_keeps_the_mode_of_an_existing_folder",
        temp.path(),
        0,
    )
    .await
    {
        return;
    }
    let dir = isolated_dir();
    let shared = dir.join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mode = || std::fs::metadata(&shared).unwrap().permissions().mode() & 0o777;
    let socket = shared.join("a.sock");
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());

    let served = start_host(&dir, &format!("unix://{}", socket.display()), None).await;
    tokio::net::UnixStream::connect(&socket)
        .await
        .expect("the new host listens");
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(mode(), 0o755);
    assert!(exited(served).await.is_ok());
    assert_eq!(mode(), 0o755);
    assert_eq!(std::fs::read_dir(&shared).unwrap().count(), 0);
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn a_host_refuses_the_socket_of_a_live_listener_and_leaves_it_alone() {
    let temp = tempfile::tempdir().unwrap();
    if !runs_isolated(
        "a_host_refuses_the_socket_of_a_live_listener_and_leaves_it_alone",
        temp.path(),
        0,
    )
    .await
    {
        return;
    }
    let dir = isolated_dir();
    let socket = dir.join("live.sock");
    let cwd = dir.to_string_lossy().into_owned();
    let listen = socket.to_string_lossy().into_owned();
    #[cfg(unix)]
    let _listener = tokio::net::UnixListener::bind(&socket).unwrap();
    #[cfg(windows)]
    let (address, _listener) = {
        use maho_rpc::{host_lifecycle::win32_pipe, socket_transport};
        let key = socket_transport::socket_secret_path(&listen).unwrap();
        let secret = socket_transport::ensure_socket_secret(std::path::Path::new(&key)).unwrap();
        let address =
            socket_transport::resolve_socket_transport_address(&listen, "win32", Some(&secret))
                .unwrap();
        let listener = win32_pipe::create_first_instance(&address).unwrap();
        (address, listener)
    };
    let core = create_host_core(rpc_config(&cwd, &cwd), &cwd, Some(&listen)).expect("host core");
    let (ready, _listening) = tokio::sync::oneshot::channel();
    let error = tokio::time::timeout(
        Duration::from_secs(120),
        run_multi_session_host_with_signals_and_ready(
            core,
            Some(listen.clone()),
            HostShutdownSignals::default(),
            ready,
        ),
    )
    .await
    .expect("the host refused")
    .expect_err("the address is taken");
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
    let error = error.to_string();
    for part in [
        format!("{listen}: address already in use by a live server"),
        format!("`mhc host stop --socket \"{listen}\"`"),
    ] {
        assert!(error.contains(&part), "{error}");
    }
    #[cfg(unix)]
    tokio::net::UnixStream::connect(&socket)
        .await
        .expect("the listener still has its socket");
    #[cfg(windows)]
    maho_rpc::host_lifecycle::win32_pipe::connect(&address, Duration::from_secs(5))
        .await
        .expect("the listener still has its pipe");
}

/// A signal ends the process without unwinding, so the host itself has to clean up before.
#[cfg(unix)]
#[tokio::test]
async fn a_host_ended_by_a_signal_leaves_nothing_beside_its_socket() {
    let temp = tempfile::tempdir().unwrap();
    let shared = temp.path().join("shared");
    if !runs_isolated(
        "a_host_ended_by_a_signal_leaves_nothing_beside_its_socket",
        temp.path(),
        143,
    )
    .await
    {
        assert_eq!(std::fs::read_dir(&shared).unwrap().count(), 0);
        return;
    }
    let dir = isolated_dir();
    let shared = dir.join("shared");
    let socket = shared.join("a.sock").to_string_lossy().into_owned();
    let served = start_host(&dir, &socket, None).await;
    // The socket and the directory it was bound in.
    assert_eq!(std::fs::read_dir(&shared).unwrap().count(), 2);
    nix::sys::signal::raise(nix::sys::signal::Signal::SIGTERM).unwrap();
    let ended = exited(served).await;
    panic!("the signal did not end the process: {ended:?}");
}

/// What the sessions started must not outlive a host whose supervisor is gone (`mhc host stop` on Windows ends only the
/// supervisor).
#[cfg(any(unix, windows))]
#[tokio::test]
async fn a_host_whose_supervisor_is_gone_cleans_up_once_and_ends() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CLEANED: AtomicUsize = AtomicUsize::new(0);
    let temp = tempfile::tempdir().unwrap();
    if !runs_isolated(
        "a_host_whose_supervisor_is_gone_cleans_up_once_and_ends",
        temp.path(),
        0,
    )
    .await
    {
        return;
    }
    let dir = isolated_dir();
    maho_rpc::multi_session_host::set_host_signal_cleanup(|| {
        CLEANED.fetch_add(1, Ordering::SeqCst);
    });
    let socket = dir.join("rpc.sock").to_string_lossy().into_owned();
    // u32::MAX is never a live pid.
    let watchdog = HostWatchdogConfig {
        ppid: Some(u64::from(u32::MAX)),
        ..Default::default()
    };
    let served = start_host(&dir, &socket, Some(watchdog)).await;
    assert!(exited(served).await.is_ok());
    assert_eq!(CLEANED.load(Ordering::SeqCst), 1);
}

/// Where the socket listener is not ported, a CLI-built host asked to listen refuses at once with an
/// error instead of serving nothing until a client gives up. Windows serves named pipes, so this
/// holds only off Unix and Windows (`run_multi_session_host_with_signals`).
#[cfg(not(any(unix, windows)))]
#[tokio::test]
async fn a_cli_built_host_refuses_a_socket_listener_where_sockets_are_unsupported() {
    use maho_cli::cli::host_runtime::create_host_core;
    use maho_rpc::multi_session_host::{HostShutdownSignals, run_multi_session_host_with_signals};
    use std::time::Duration;
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_string_lossy().into_owned();
    let socket = temp.path().join("rpc.sock");
    let socket_text = socket.to_string_lossy().into_owned();
    let core = create_host_core(rpc_config(&cwd, &cwd), &cwd, Some(socket_text.as_str()))
        .expect("host core");
    let signals = HostShutdownSignals {
        watchdog: None,
        empty_exit_ms: Some(2_000.0),
    };
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        run_multi_session_host_with_signals(core, Some(socket_text), signals),
    )
    .await
    .expect("the host answered the listen request at once");
    assert!(result.is_err(), "a host that cannot listen reports it");
    assert!(!socket.exists(), "a refused listener binds no endpoint");
}
