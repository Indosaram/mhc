//! senpi `dispatchInternalSupervisor` (main.ts:930, modes/rpc/supervisor-route.ts): the internal
//! supervisor route is answered before the public parser, and argv that merely mentions the
//! sentinel falls through to that parser unchanged.
#[test]
fn the_internal_route_flag_is_the_one_the_launcher_emits() {
    assert_eq!(
        maho_rpc::supervisor_route::INTERNAL_SUPERVISOR_ROUTE_FLAG,
        maho_rpc::host_lifecycle::INTERNAL_SUPERVISOR_FLAG
    );
    let launch = maho_rpc::host_launch::host_launch(
        std::path::PathBuf::from("mhc"),
        &["--socket".to_owned(), "s".to_owned()],
    );
    assert_eq!(
        launch.args.first().map(String::as_str),
        Some(maho_rpc::supervisor_route::INTERNAL_SUPERVISOR_ROUTE_FLAG)
    );
}

#[tokio::test]
async fn dispatch_declines_argv_that_merely_mentions_the_sentinel() {
    let argv = [
        "--model".to_owned(),
        maho_rpc::supervisor_route::INTERNAL_SUPERVISOR_ROUTE_FLAG.to_owned(),
    ];
    assert!(!maho_rpc::supervisor_route::dispatch_internal_supervisor(&argv).await);
}

/// Its launcher sends the supervisor's stderr to the endpoint's log: a start that fails has to say why there.
#[test]
fn a_supervisor_that_cannot_start_prints_its_cause_and_exits_2() {
    let temp = tempfile::tempdir().unwrap();
    // The agent directory is a regular file, so no daemon directory can be created in it.
    let agent_dir = temp.path().join("agent");
    std::fs::write(&agent_dir, "").unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_mhc"))
        .arg(maho_rpc::supervisor_route::INTERNAL_SUPERVISOR_ROUTE_FLAG)
        .arg("--socket")
        .arg(temp.path().join("h.sock"))
        .arg("--agent-dir")
        .arg(&agent_dir)
        .env("HOME", temp.path())
        .env("USERPROFILE", temp.path())
        .env("OMO_CODING_AGENT_DIR", temp.path())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    let cause = stderr
        .lines()
        .find_map(|line| line.strip_prefix("mhc host supervisor: "));
    assert!(cause.is_some_and(|cause| !cause.is_empty()), "{stderr}");
}
