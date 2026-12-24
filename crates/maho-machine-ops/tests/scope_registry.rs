#[cfg(not(windows))]
mod unix_scope_registry_tests {
    use maho_machine_ops::process::exec::curated_env;
    use maho_machine_ops::process::in_process_holder::create_in_process_holder_link;
    use maho_machine_ops::process::scopes::SCOPE_ENV;
    use maho_machine_ops::{
        AbortSignal, DEFAULT_LIMITS, EnvMode, ExecRequest, LocalMachineOpsOptions, OpContext,
        OpPrincipal, OpScope, PolicyHooks, PrincipalKind, create_local_machine_ops,
    };
    use std::collections::BTreeMap;

    fn ctx() -> OpContext {
        OpContext {
            scope: OpScope {
                id: "scope-registry-test".to_owned(),
                root: None,
            },
            principal: OpPrincipal {
                kind: PrincipalKind::LocalSession,
                id: "scope-registry-test".to_owned(),
            },
            signal: AbortSignal::default(),
            limits: DEFAULT_LIMITS,
            policy: PolicyHooks::default(),
            audit: None,
            path_lock: None,
        }
    }

    async fn env_keys(ops: &dyn maho_machine_ops::MachineOps) -> Vec<String> {
        let mut env = BTreeMap::new();
        if let Ok(path) = std::env::var("PATH") {
            env.insert("PATH".to_owned(), path);
        }
        env.insert("MARKER".to_owned(), "1".to_owned());
        let result = ops
            .process()
            .exec(
                ExecRequest {
                    command: "env".to_owned(),
                    env_mode: EnvMode::Exact,
                    env: Some(env),
                    ..Default::default()
                },
                &ctx(),
            )
            .await
            .expect("env exec");
        assert_eq!(result.exit_code, Some(0));
        let mut keys: Vec<String> = String::from_utf8_lossy(&result.stdout)
            .split('\n')
            .filter_map(|line| line.split_once('=').map(|(k, _)| k.to_owned()))
            .collect();
        keys.sort();
        keys
    }

    #[tokio::test]
    async fn without_state_dir_records_no_token_writes_nothing_and_adds_no_scope_var() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = tokio::fs::canonicalize(temp.path())
            .await
            .expect("canonicalize");
        let ops = create_local_machine_ops(LocalMachineOpsOptions {
            state_dir: None,
            holder: create_in_process_holder_link(),
            limits: None,
            kill_process_tree: None,
            resolve_fd: None,
        });
        let result = ops
            .process()
            .exec(
                ExecRequest {
                    command: "env".to_owned(),
                    cwd: Some(base.clone()),
                    ..Default::default()
                },
                &ctx(),
            )
            .await
            .expect("exec env");
        assert_eq!(result.exit_code, Some(0));
        assert!(
            !String::from_utf8_lossy(&result.stdout).contains(&format!("{SCOPE_ENV}=")),
            "should not set scope env without stateDir"
        );
        assert!(result.scope_token.is_none());
        let mut rd = tokio::fs::read_dir(&base).await.expect("readdir");
        assert!(rd.next_entry().await.expect("next_entry").is_none());
    }

    #[tokio::test]
    async fn registry_adds_exact_senpi_machine_scope_env_var() {
        let temp = tempfile::tempdir().expect("tempdir");
        let without = env_keys(&*create_local_machine_ops(LocalMachineOpsOptions {
            state_dir: None,
            holder: create_in_process_holder_link(),
            limits: None,
            kill_process_tree: None,
            resolve_fd: None,
        }))
        .await;
        let with_registry = env_keys(&*create_local_machine_ops(LocalMachineOpsOptions {
            state_dir: Some(temp.path().join("state")),
            holder: create_in_process_holder_link(),
            limits: None,
            kill_process_tree: None,
            resolve_fd: None,
        }))
        .await;
        assert_eq!(SCOPE_ENV, "SENPI_MACHINE_SCOPE");
        let mut expected = without;
        expected.push(SCOPE_ENV.to_owned());
        expected.sort();
        assert_eq!(with_registry, expected);
        let _ = curated_env();
    }

    #[tokio::test]
    async fn exec_still_records_token_after_scopes_dir_removed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let ops = create_local_machine_ops(LocalMachineOpsOptions {
            state_dir: Some(state_dir.clone()),
            holder: create_in_process_holder_link(),
            limits: None,
            kill_process_tree: None,
            resolve_fd: None,
        });
        assert_eq!(
            ops.process()
                .exec(
                    ExecRequest {
                        command: "true".to_owned(),
                        ..Default::default()
                    },
                    &ctx(),
                )
                .await
                .expect("true")
                .exit_code,
            Some(0)
        );
        tokio::fs::remove_dir_all(state_dir.join("machine"))
            .await
            .expect("rm machine dir");
        let again = ops
            .process()
            .exec(
                ExecRequest {
                    command: format!(
                        "cat \"{}/$SENPI_MACHINE_SCOPE.json\"",
                        state_dir.join("machine").join("scopes").display()
                    ),
                    ..Default::default()
                },
                &ctx(),
            )
            .await
            .expect("cat scope json");
        assert_eq!(again.exit_code, Some(0));
        let parsed: serde_json::Value =
            serde_json::from_slice(&again.stdout).expect("parse scope json");
        assert_eq!(parsed["token"].as_str(), again.scope_token.as_deref());
    }
}

mod scope_leader_tests {
    use maho_machine_ops::process::exec::{KillTreeFn, default_kill_tree};
    use maho_machine_ops::process::scopes::{ScopeRegistry, StartTimeLookup};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::process::{Child, ChildStdin, Command};

    const LIMIT: Duration = Duration::from_secs(30);

    /// A child that runs until its input closes. The input is returned apart, because `Child::wait` closes it.
    fn spawn_leader() -> (Child, ChildStdin, u32) {
        #[cfg(unix)]
        let mut cmd = {
            let mut cmd = Command::new("cat");
            cmd.process_group(0);
            cmd
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut cmd = Command::new("findstr");
            cmd.arg("x");
            cmd
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn leader");
        let stdin = child.stdin.take().expect("leader input");
        let pid = child.id().expect("leader pid");
        (child, stdin, pid)
    }

    /// Records the pids that a sweep hands over instead of ending them.
    fn recording_kill() -> (KillTreeFn, Arc<Mutex<Vec<u32>>>) {
        let killed = Arc::new(Mutex::new(Vec::new()));
        let kill: KillTreeFn = {
            let killed = Arc::clone(&killed);
            Arc::new(move |pid| killed.lock().expect("killed pids").push(pid))
        };
        (kill, killed)
    }

    #[tokio::test]
    async fn sweep_ends_a_leader_with_the_recorded_start() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (mut child, _stdin, pid) = spawn_leader();
        let registry =
            ScopeRegistry::new(temp.path().join("state"), Arc::new(default_kill_tree), None);
        registry
            .record("token-live", "test", "leader")
            .await
            .expect("record");
        registry.attach("token-live", pid);

        let tokens = ["token-live".to_owned()];
        let (status, ()) = tokio::time::timeout(LIMIT, async {
            tokio::join!(child.wait(), registry.sweep(&tokens))
        })
        .await
        .expect("the sweep ends the leader");

        let status = status.expect("wait for the leader");
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(
                status.signal(),
                Some(nix::sys::signal::Signal::SIGHUP as i32)
            );
        }
        #[cfg(windows)]
        assert!(!status.success(), "{status}");
        assert!(!registry.token_path("token-live").exists());
    }

    #[tokio::test]
    async fn sweep_spares_a_process_whose_start_differs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (mut child, stdin, pid) = spawn_leader();
        let reads = Arc::new(AtomicUsize::new(0));
        let lookup: StartTimeLookup = {
            let reads = Arc::clone(&reads);
            Arc::new(move |_pid| {
                let start = match reads.fetch_add(1, Ordering::SeqCst) {
                    0 => "start-recorded",
                    _ => "start-of-a-reused-pid",
                };
                Box::pin(std::future::ready(Some(start.to_owned())))
            })
        };
        let (kill, killed) = recording_kill();
        let registry = ScopeRegistry::new(temp.path().join("state"), kill, Some(lookup));
        registry.attach("token-reused", pid);
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "attach reads the start before it returns"
        );
        registry.sweep(&["token-reused".to_owned()]).await;

        assert!(reads.load(Ordering::SeqCst) > 1);
        assert_eq!(*killed.lock().expect("killed pids"), Vec::<u32>::new());
        // Only the end of its input ends the child, so a signal would show in the status. `findstr` answers 1 when
        // nothing matched.
        drop(stdin);
        let status = tokio::time::timeout(LIMIT, child.wait())
            .await
            .expect("the child ends with its input")
            .expect("wait for the child");
        assert_eq!(status.code(), Some(if cfg!(windows) { 1 } else { 0 }));
    }

    #[tokio::test]
    async fn sweep_removes_a_scope_whose_leader_exited() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (mut child, stdin, pid) = spawn_leader();
        let (kill, killed) = recording_kill();
        let registry = ScopeRegistry::new(temp.path().join("state"), kill, None);
        registry
            .record("token-dead", "test", "leader")
            .await
            .expect("record");
        registry.attach("token-dead", pid);
        drop(stdin);
        tokio::time::timeout(LIMIT, child.wait())
            .await
            .expect("the leader ends with its input")
            .expect("wait for the leader");
        registry.sweep(&["token-dead".to_owned()]).await;

        assert_eq!(*killed.lock().expect("killed pids"), Vec::<u32>::new());
        assert!(!registry.token_path("token-dead").exists());
    }
}
