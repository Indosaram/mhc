#![cfg(unix)]
#[tokio::test]
async fn endpoint_ownership_depends_on_acceptance_not_a_protocol_response() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("host.sock");
    assert!(!maho_rpc::host_ensure::public_endpoint_accepts(path.to_str().unwrap()).await);
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let accept = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut byte = [0];
        let _ = socket.readable().await;
        let _ = socket.try_read(&mut byte);
    };
    let (probe, ()) = tokio::join!(
        maho_rpc::host_ensure::public_endpoint_accepts(path.to_str().unwrap()),
        accept
    );
    assert!(probe);
    drop(listener);
    assert!(!maho_rpc::host_ensure::public_endpoint_accepts(path.to_str().unwrap()).await);
    assert!(maho_rpc::host_ensure::public_endpoint_accepts("\0abstract").await);
}

#[tokio::test]
async fn early_spawn_failure_reaps_child_and_removes_its_registration() {
    use maho_rpc::host_decision::{
        HostDecisionClient, HostDecisionPolicy, REQUIRED_HOST_CAPABILITIES,
    };
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("host.sock");
    let socket = path.to_str().unwrap();
    let client = HostDecisionClient {
        protocol_version: 1,
        required_capabilities: REQUIRED_HOST_CAPABILITIES
            .iter()
            .map(|value| (*value).into())
            .collect(),
        identity: maho_core::engine_build_identity::engine_build_identity().clone(),
        launch_profile: None,
        started_by_us: false,
        platform: "linux".into(),
    };
    let mut prepared = maho_rpc::host_ensure::prepare_ensure_host(
        socket,
        temp.path(),
        client,
        HostDecisionPolicy::Never,
    )
    .await
    .unwrap();
    let launch = maho_rpc::host_launch::HostLaunch {
        command: "/usr/bin/false".into(),
        args: vec![],
    };
    let settings = maho_rpc::host_daemon_state::HostDaemonSettings {
        socket: socket.into(),
        capabilities: vec![],
        cold_start: "transient".into(),
        idle_exit_ms: 1000.,
        generation: 0.,
        instance_id: "failed-native".into(),
    };
    let result = maho_rpc::host_ensure::start_host(
        &prepared,
        socket,
        &launch,
        maho_rpc::host_ensure::HostStartOptions {
            env: maho_support::utf8_env(),
            removed_env: Vec::new(),
            settings,
            launch_profile_id: "profile".into(),
            timeout: std::time::Duration::from_secs(2),
            owner: false,
        },
    )
    .await;
    let error = result.err().unwrap().to_string();
    let log = prepared.paths.stderr_log.to_string_lossy().into_owned();
    assert!(error.starts_with("RPC socket host exited before ready"));
    assert!(error.ends_with(&format!("; see {log}")), "{error}");
    assert!(!prepared.paths.pointer_file.exists());
    assert!(
        !prepared
            .paths
            .generations_dir
            .join("failed-native")
            .exists()
    );
    prepared.lock.release().unwrap();
}

#[tokio::test]
async fn ensure_preflight_probes_under_the_shared_ownership_lock() {
    use maho_rpc::host_decision::{
        HostDecision, HostDecisionClient, HostDecisionPolicy, REQUIRED_HOST_CAPABILITIES,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("host.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let client = HostDecisionClient {
        protocol_version: 1,
        required_capabilities: REQUIRED_HOST_CAPABILITIES
            .iter()
            .map(|value| (*value).into())
            .collect(),
        identity: maho_core::engine_build_identity::engine_build_identity().clone(),
        launch_profile: None,
        started_by_us: false,
        platform: "linux".into(),
    };
    let serve = async {
        let (socket, _) = listener.accept().await.unwrap();
        let (read, mut write) = socket.into_split();
        let mut lines = tokio::io::BufReader::new(read).lines();
        let request: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let reply = serde_json::json!({"id":request["id"],"type":"response","command":"get_protocol_info","success":true,"data":{"protocolVersion":1,"serverVersion":"native","capabilities":REQUIRED_HOST_CAPABILITIES}});
        write
            .write_all(
                maho_rpc::jsonl::serialize_json_line(&reply)
                    .unwrap()
                    .as_bytes(),
            )
            .await
            .unwrap();
    };
    let (prepared, ()) = tokio::join!(
        maho_rpc::host_ensure::prepare_ensure_host(
            path.to_str().unwrap(),
            temp.path(),
            client,
            HostDecisionPolicy::Never
        ),
        serve
    );
    let mut prepared = prepared.unwrap();
    assert!(matches!(prepared.decision, HostDecision::Reuse { .. }));
    assert!(prepared.protocol.is_some());
    let immediate = maho_rpc::ownership_safe_lock::LockRetries {
        retries: 0,
        min_timeout: std::time::Duration::ZERO,
        max_timeout: std::time::Duration::ZERO,
    };
    assert!(
        maho_rpc::ownership_safe_lock::acquire_ownership_safe_lock(
            &prepared.paths.lock_file,
            immediate
        )
        .await
        .is_err()
    );
    std::fs::write(&prepared.paths.legacy_pid_file,serde_json::json!({"pid":std::process::id(),"processStartTime":maho_rpc::host_reservations::read_process_start_time(std::process::id())}).to_string()).unwrap();
    assert_eq!(
        maho_rpc::host_ensure::start_refusal(&prepared, path.to_str().unwrap())
            .await
            .unwrap(),
        Some("legacy_host")
    );
    assert!(prepared.paths.legacy_pid_file.exists());
    prepared.lock.release().unwrap();
}

#[tokio::test]
async fn managed_stop_never_signals_a_live_process_with_unknown_identity() {
    let owner = maho_rpc::host_daemon_registration::RegisteredHost {
        pid: std::process::id(),
        process_start_time: None,
        socket: None,
        instance_id: "unknown".into(),
        generation: 0.,
        writer: None,
    };
    assert!(
        maho_rpc::host_ensure::stop_managed_host(&owner, std::time::Duration::ZERO)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn host_runner_reuse_reports_identity_without_recording_spawn_environment() {
    use maho_rpc::host_decision::{
        HostDecisionClient, HostDecisionPolicy, REQUIRED_HOST_CAPABILITIES,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("host.sock");
    let socket = path.to_str().unwrap();
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let serve = async {
        for _ in 0..3 {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = tokio::io::BufReader::new(read).lines();
            let request: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let reply = serde_json::json!({"type":"response","id":request["id"],"command":"get_protocol_info","success":true,"data":{"protocolVersion":1,"serverVersion":"native","capabilities":REQUIRED_HOST_CAPABILITIES,"instanceId":"existing","generation":2}});
            write
                .write_all(
                    maho_rpc::jsonl::serialize_json_line(&reply)
                        .unwrap()
                        .as_bytes(),
                )
                .await
                .unwrap();
        }
    };
    let client = HostDecisionClient {
        protocol_version: 1,
        required_capabilities: REQUIRED_HOST_CAPABILITIES
            .iter()
            .map(|value| (*value).into())
            .collect(),
        identity: maho_core::engine_build_identity::engine_build_identity().clone(),
        launch_profile: None,
        started_by_us: false,
        platform: "linux".into(),
    };
    let request = maho_rpc::host_runner::EnsureRequest {
        client,
        policy: HostDecisionPolicy::Never,
        launch: maho_rpc::host_launch::HostLaunch {
            command: "/usr/bin/false".into(),
            args: vec![],
        },
        start: maho_rpc::host_ensure::HostStartOptions {
            env: Default::default(),
            removed_env: Vec::new(),
            settings: maho_rpc::host_daemon_state::HostDaemonSettings {
                socket: socket.into(),
                capabilities: vec![],
                cold_start: "transient".into(),
                idle_exit_ms: 1000.,
                generation: 0.,
                instance_id: "unused".into(),
            },
            launch_profile_id: "profile".into(),
            timeout: std::time::Duration::from_secs(2),
            owner: false,
        },
        handoff: maho_rpc::host_handoff::HandoffOptions {
            host_args: vec![],
            policy: None,
            env: Default::default(),
            expected_runtime_build_id: None,
            launch_profile_id: "profile".into(),
            readiness_ms: 2000,
            launch: None,
        },
        env_keys: vec!["PATH".into()],
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            maho_rpc::host_runner::ensure_outcome(socket, temp.path(), request),
            serve
        )
    })
    .await
    .unwrap();
    let result = result.unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.payload["action"], "reuse");
    assert_eq!(result.payload["instanceId"], "existing");
    assert_eq!(result.payload["generation"], 2.);
    assert_eq!(result.payload["reused"], true);
    let paths = maho_rpc::host_daemon_paths::create_host_daemon_paths(socket, temp.path());
    assert!(!paths.dir.join("env-keys.json").exists());
}

/// A registered host of an older engine: a child process stands for it, and a listener answers its socket.
async fn restart_older_host(sessions: serde_json::Value) -> (std::io::Result<bool>, bool) {
    use maho_rpc::host_decision::{
        HostDecision, HostDecisionClient, HostDecisionPolicy, REQUIRED_HOST_CAPABILITIES,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let temp = tempfile::tempdir().expect("older host fixture");
    let path = temp.path().join("host.sock");
    let socket = path.to_str().expect("older host fixture");
    let mut old = tokio::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("older host fixture");
    let pid = old.id().expect("older host fixture");
    let paths = maho_rpc::host_daemon_paths::create_host_daemon_paths(socket, temp.path());
    maho_rpc::host_daemon_paths::create_daemon_directories(&paths).expect("older host fixture");
    maho_rpc::host_daemon_registration::write_host_registration(
        &paths,
        &maho_rpc::host_daemon_registration::HostRegistration {
            pid,
            process_start_time: maho_rpc::host_reservations::read_process_start_time(pid),
            socket: socket.into(),
            instance_id: "old".into(),
            generation: 0.,
            launch_profile_id: String::new(),
            build: None,
        },
    )
    .expect("older host fixture");
    let generation = maho_rpc::host_daemon_paths::generation_paths(&paths, "old");
    maho_rpc::host_stop_intent::write_drain_watch(&generation.drain_watch_file, pid)
        .expect("older host fixture");

    let profile = maho_rpc::protocol_identity::launch_profile_from_core(
        maho_rpc::host_protocol_info::RpcLaunchProfileCore {
            extensions: vec![],
            multi_session: true,
            session_runtime: maho_rpc::host_protocol_info::SessionRuntimeKind::InProcess,
        },
    )
    .expect("older host fixture");
    let info = serde_json::json!({
        "protocolVersion": 1, "serverVersion": "old", "instanceId": "old", "generation": 0,
        "capabilities": REQUIRED_HOST_CAPABILITIES, "launch_profile": profile,
        "engineVersion": "2026.9.16", "engineOrdinal": [2026, 9, 16, 0, 0],
    });
    let listener = tokio::net::UnixListener::bind(&path).expect("older host fixture");
    // The old host: it answers until it is asked to drain, then leaves with its socket.
    let (asked, asked_rx) = tokio::sync::oneshot::channel();
    let watch = maho_rpc::host_stop_intent::watch_drain_request(
        generation.drain_request_file.clone(),
        {
            let mut asked = Some(asked);
            move |_| {
                if let Some(asked) = asked.take() {
                    let _ = asked.send(());
                }
            }
        },
        None,
    );
    let public = path.clone();
    let host = tokio::spawn(async move {
        let serve = async {
            loop {
                let (stream, _) = listener.accept().await.expect("older host fixture");
                let (read, mut write) = stream.into_split();
                let mut lines = tokio::io::BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: serde_json::Value =
                        serde_json::from_str(&line).expect("older host fixture");
                    let data = if request["type"] == "list_sessions" {
                        serde_json::json!({"sessions": sessions})
                    } else {
                        info.clone()
                    };
                    let reply = serde_json::json!({"type":"response","id":request["id"],"command":request["type"],"success":true,"data":data});
                    write
                        .write_all(
                            maho_rpc::jsonl::serialize_json_line(&reply)
                                .expect("older host fixture")
                                .as_bytes(),
                        )
                        .await
                        .expect("older host fixture");
                }
            }
        };
        tokio::select! {
            () = serve => {}
            _ = asked_rx => {}
        }
        std::fs::remove_file(public).expect("older host fixture");
        old.kill().await.expect("older host fixture");
    });
    let client = HostDecisionClient {
        protocol_version: 1,
        required_capabilities: vec![],
        identity: maho_core::engine_build_identity::engine_build_identity_from(
            &maho_core::engine_build_identity::EngineBuildInput {
                version: "2026.9.17".into(),
                ..Default::default()
            },
        ),
        launch_profile: Some(profile),
        started_by_us: false,
        platform: "win32".into(),
    };
    let prepared = maho_rpc::host_ensure::prepare_ensure_host(
        socket,
        temp.path(),
        client,
        HostDecisionPolicy::Upgrade,
    )
    .await
    .expect("older host fixture");
    assert!(matches!(prepared.decision, HostDecision::Restart { .. }));
    let result = maho_rpc::host_ensure::ensure_prepared_host(
        prepared,
        socket,
        temp.path(),
        &maho_rpc::host_launch::HostLaunch {
            command: "/usr/bin/false".into(),
            args: vec![],
        },
        maho_rpc::host_ensure::HostStartOptions {
            env: maho_support::utf8_env(),
            removed_env: Vec::new(),
            settings: maho_rpc::host_daemon_state::HostDaemonSettings {
                socket: socket.into(),
                capabilities: vec![],
                cold_start: "transient".into(),
                idle_exit_ms: 1000.,
                generation: 0.,
                instance_id: "new".into(),
            },
            launch_profile_id: "profile".into(),
            timeout: std::time::Duration::from_secs(2),
            owner: false,
        },
        maho_rpc::host_handoff::HandoffOptions {
            host_args: vec![],
            policy: None,
            env: Default::default(),
            expected_runtime_build_id: None,
            launch_profile_id: "profile".into(),
            readiness_ms: 2000,
            launch: None,
        },
    )
    .await
    .map(|ensured| {
        matches!(ensured, maho_rpc::host_ensure::EnsuredHost::Reused { pid: reused } if reused == pid)
    });
    let left = host.is_finished();
    watch.stop();
    host.abort();
    (result, left)
}

#[tokio::test]
async fn an_idle_older_windows_host_is_drained_before_this_build_starts() {
    let (result, _) = restart_older_host(serde_json::json!([])).await;
    // The launch command is `false`: reaching it proves the old host was gone and a start was attempted.
    let error = result.unwrap_err().to_string();
    assert!(
        error.starts_with("RPC socket host exited before ready"),
        "{error}"
    );
}

#[tokio::test]
async fn an_older_windows_host_with_a_session_is_kept() {
    let (result, left) = restart_older_host(serde_json::json!([{"sessionId": "s"}])).await;
    assert!(result.unwrap(), "attached to the running host");
    assert!(!left, "the running host was not asked to leave");
}
