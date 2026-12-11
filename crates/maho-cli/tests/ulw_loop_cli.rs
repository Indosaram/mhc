//! Subprocess QA for `mhc ulw-loop`: the shipped binary answers the command before any chat,
//! extension or metadata handling, and the loop state survives separate processes.

use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const SESSION: &str = "qa1";
const DEADLINE: Duration = Duration::from_secs(120);

struct Home {
    root: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("home"),
        }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    /// `mhc ulw-loop <args>` with a home, agent dir and data dir inside the tempdir and none of
    /// the session variables set.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mhc"));
        command
            .env("HOME", self.path())
            .env("CODING_AGENT_DIR", self.path().join("agent"))
            .env("MNEMOPI_DATA_DIR", self.path().join("mnemopi"))
            .env_remove("OMO_ULW_LOOP_SESSION_ID")
            .env_remove("CODEX_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PI_SESSION_ID")
            .env_remove("OMO_AGENT_TOOLKIT_SURFACE")
            .current_dir(self.path())
            .arg("ulw-loop")
            .args(args)
            .stdin(Stdio::null());
        command
    }

    fn scoped(&self, args: &[&str]) -> Command {
        let mut command = self.command(args);
        command.env("PI_SESSION_ID", SESSION);
        command
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.scoped(args).output().expect("mhc runs");
        assert!(
            output.status.success(),
            "{args:?} failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("one JSON document on stdout")
    }
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("utf-8 stdout")
}

#[test]
fn the_loop_cli_runs_the_whole_flow_through_the_shipped_binary() {
    // Given a directory and a session id in PI_SESSION_ID.
    let home = Home::new();
    // When a plan is created, started, given evidence and inspected, each in its own process.
    let created = home.json(&["create-goals", "--brief", "- add retry", "--json"]);
    let started = home.json(&["complete-goals", "--json"]);
    let recorded = home.json(&[
        "record-evidence",
        "--goal-id",
        "G001-add-retry",
        "--criterion-id",
        "C001",
        "--status",
        "pass",
        "--evidence",
        "curl ok @tree:abc123",
        "--json",
    ]);
    let status = home.json(&["status", "--json"]);
    // Then the processes share the state: one story, the plan objective, the evidence, the attempt dir.
    assert_eq!(created["summary"]["total"], 1);
    assert_eq!(
        started["instruction"]["json"]["objective"],
        created["plan"]["codexObjective"]
    );
    assert_eq!(
        recorded["criterion"]["capturedEvidence"],
        "curl ok @tree:abc123"
    );
    assert_eq!(
        status["currentAttemptDir"],
        ".omo/evidence/ulw/qa1/G001-add-retry/a1"
    );
    assert!(
        home.path()
            .join(".omo/ulw-loop/qa1/revisions/00000001.json")
            .is_file()
    );
}

#[test]
fn without_a_session_scope_the_binary_refuses_instead_of_using_a_shared_directory() {
    // Given no session variable and no --session-id.
    let home = Home::new();
    // When status runs.
    let output = home
        .command(&["status", "--json"])
        .output()
        .expect("mhc runs");
    // Then it exits 1 with the scope error as JSON and creates no state.
    assert_eq!(output.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&output.stdout).expect("JSON on stdout");
    assert_eq!(doc["error"]["code"], "ULW_LOOP_SESSION_SCOPE_REQUIRED");
    assert!(!home.path().join(".omo").exists());
}

#[test]
fn help_is_the_loop_usage_not_the_top_level_help_and_never_a_chat_prompt() {
    // Given the top-level help of the same binary.
    let home = Home::new();
    let top_level = Command::new(env!("CARGO_BIN_EXE_mhc"))
        .env("HOME", home.path())
        .env("CODING_AGENT_DIR", home.path().join("agent"))
        .current_dir(home.path())
        .arg("--help")
        .stdin(Stdio::null())
        .output()
        .expect("mhc --help runs");
    // When ulw-loop is asked for help in the three spellings.
    for word in ["help", "--help", "-h"] {
        let output = home.command(&[word]).output().expect("mhc runs");
        // Then the loop usage is printed, with exit 0, and it is not the top-level help.
        assert!(output.status.success(), "{word}");
        let text = stdout_of(&output);
        assert!(text.contains("Usage: mhc ulw-loop"), "{word}: {text}");
        assert!(text.contains("create-goals"), "{word}");
        assert_ne!(text, stdout_of(&top_level), "{word}");
    }
}

#[test]
fn an_unknown_subcommand_is_a_json_error_with_exit_one() {
    // Given a word that is not a subcommand.
    let home = Home::new();
    // When it runs with --json.
    let output = home
        .command(&["bogus", "--json"])
        .output()
        .expect("mhc runs");
    // Then the error code is on stdout and the exit code is 1.
    assert_eq!(output.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&output.stdout).expect("JSON on stdout");
    assert_eq!(doc["error"]["code"], "ULW_LOOP_SUBCOMMAND_UNKNOWN");
}

#[test]
fn concurrent_processes_record_their_own_evidence_without_losing_any() {
    // Given a plan with nine criteria.
    let home = Home::new();
    home.json(&["create-goals", "--brief", "- one\n- two\n- three", "--json"]);
    let targets: Vec<(&str, &str)> = ["G001-one", "G002-two", "G003-three"]
        .into_iter()
        .flat_map(|goal| {
            ["C001", "C002", "C003"]
                .into_iter()
                .map(move |criterion| (goal, criterion))
        })
        .take(8)
        .collect();
    // When eight processes each record a different criterion at the same time.
    let (sender, receiver) = mpsc::channel();
    for &(goal, criterion) in &targets {
        let child = home
            .scoped(&[
                "record-evidence",
                "--goal-id",
                goal,
                "--criterion-id",
                criterion,
                "--status",
                "pass",
                "--evidence",
                "recorded in parallel",
                "--json",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn mhc");
        let sender = sender.clone();
        std::thread::spawn(move || {
            let _ = sender.send(child.wait_with_output());
        });
    }
    drop(sender);
    // Then every process exits successfully within the deadline and all eight results are kept.
    for _ in &targets {
        let output = receiver
            .recv_timeout(DEADLINE)
            .expect("a child finished before the deadline")
            .expect("wait for the child");
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let status = home.json(&["status", "--json"]);
    assert_eq!(status["summary"]["criteria"]["pass"], 8);
}
