//! The headless sessions the thread tools start (cli/session_gateway.rs), with the real binary.

use maho_cli::cli::session_gateway::{HeadlessSession, launch_headless};
use maho_gateway::threads::{
    LaunchSpec, Launched, SessionLauncher, ThreadCaller, ThreadEnv, run as run_tool,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(120);
const HOME: &str = "MHC_TEST_THREAD_HOME";

/// Starts the built `mhc` and keeps its session, which ends with the launcher at the latest.
#[derive(Debug, Default)]
struct BinaryLauncher(Mutex<Option<Arc<HeadlessSession>>>);

impl BinaryLauncher {
    fn session(&self) -> Option<Arc<HeadlessSession>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl SessionLauncher for BinaryLauncher {
    fn launch(&self, spec: &LaunchSpec) -> Result<Launched, String> {
        let session = Arc::new(launch_headless(Path::new(env!("CARGO_BIN_EXE_mhc")), spec)?);
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(session.clone());
        Ok(Launched {
            pane: None,
            abort: Box::new(move || session.stop()),
        })
    }
}

impl Drop for BinaryLauncher {
    fn drop(&mut self) {
        if let Some(session) = self.session()
            && let Err(error) = session.stop()
        {
            eprintln!("{error}");
        }
    }
}

async fn call(env: &ThreadEnv, tool: &str, params: Value) -> Value {
    let outcome = run_tool(env, tool, &params).await;
    assert!(!outcome.is_error, "{tool}: {}", outcome.text);
    outcome.details
}

/// The session's standard input is at its end from the start. It still answers, and closing it ends the process.
#[tokio::test]
async fn a_headless_thread_answers_until_it_is_closed_and_then_its_process_ends() {
    let Some(home) = std::env::var_os(HOME).map(PathBuf::from) else {
        return rerun_with_own_home().await;
    };
    let cwd = home.join("work");
    std::fs::create_dir(&cwd).expect("work folder");
    let launcher = Arc::new(BinaryLauncher::default());
    let mut env = ThreadEnv::new(
        maho_gateway::Store::new(home.join("gateway")),
        ThreadCaller {
            session_id: "caller".to_owned(),
            cwd,
            can_launch: true,
            ..ThreadCaller::default()
        },
        3,
    );
    env.launcher = Some(launcher.clone());
    env.boot_wait = BOUND;
    env.reply_wait = BOUND;

    let created = call(&env, "thread_create", json!({"name": "worker"})).await;
    let thread = created["thread"].as_str().expect("thread id");
    let session = launcher.session().expect("started session");
    // The reply comes from the session itself.
    let renamed = call(
        &env,
        "thread_rename",
        json!({"thread": thread, "name": "renamed", "all_scope": true}),
    )
    .await;
    assert_eq!(renamed["name"], "renamed");
    assert!(renamed.get("applied").is_none(), "{renamed}");
    assert!(!session.wait_exit(Duration::ZERO));

    let closed = call(
        &env,
        "thread_close",
        json!({"thread": thread, "all_scope": true}),
    )
    .await;
    assert_eq!(closed["closed"], true, "{closed}");
    assert!(
        session.wait_exit(BOUND),
        "the process of a closed thread ends"
    );
}

/// Runs the test alone in a process whose home is a temporary folder: the started `mhc` inherits it.
async fn rerun_with_own_home() {
    let home = tempfile::tempdir().expect("temporary home");
    let agent = home.path().join("agent");
    std::fs::create_dir_all(home.path().join(".omo")).expect("state folder");
    // Its detached lanes would outlive the session and write into the deleted home.
    std::fs::write(
        home.path().join(".omo/omo.jsonc"),
        "{\"memory\":{\"enabled\":false}}\n",
    )
    .expect("memory switched off");
    std::fs::create_dir(&agent).expect("agent folder");
    // A session needs a model to start; nothing asks it.
    std::fs::write(
        agent.join("models.json"),
        json!({"providers": {"offline": {
            "api": "openai-completions",
            "baseUrl": "http://127.0.0.1:9/v1",
            "apiKey": "offline-fixture",
            "models": [{"id": "offline", "reasoning": false, "input": ["text"], "contextWindow": 128_000, "maxTokens": 4096}],
        }}})
        .to_string(),
    )
    .expect("models.json");
    let mut command = tokio::process::Command::new(std::env::current_exe().expect("test binary"));
    command
        .args([
            "--exact",
            "session_gateway::a_headless_thread_answers_until_it_is_closed_and_then_its_process_ends",
            "--nocapture",
        ])
        .env(HOME, home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("MAHO_CODING_AGENT_DIR", &agent)
        .env("PI_OFFLINE", "1")
        .env_remove("MAHO_GATEWAY")
        .env_remove("__PI_INTERNAL_SPAWN")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(BOUND * 4, command.output())
        .await
        .expect("the test process ended in time")
        .expect("start the test process");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
