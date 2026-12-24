//! Subprocess QA for the shipped memory command (`mhc memory ...`), the only memory surface
//! this build ships.
//!
//! Every other memory test in this workspace exercises a library function directly, so a break in the
//! wiring between `run_memory_entry` and the store would pass all of them. These tests only ever talk
//! to the built binary and to files it creates.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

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

    fn agent_dir(&self) -> PathBuf {
        self.path().join("agent")
    }

    /// The shipped binary with an environment that cannot reach the developer's own memory store:
    /// `HOME`, the agent directory and the mnemopi data directory all point inside the tempdir, and the
    /// ambient environment is cleared so no `MNEMOPI_DATA_DIR` or `CODING_AGENT_DIR` leaks in.
    fn command(&self, dir: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mhc"));
        command
            .env_clear()
            .env("HOME", self.path())
            .env("CODING_AGENT_DIR", self.agent_dir())
            .env("MNEMOPI_DATA_DIR", self.path().join("mnemopi"))
            .env("PATH", "/usr/bin:/bin")
            .current_dir(dir);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(self.path(), args)
    }

    fn run_in(&self, dir: &Path, args: &[&str]) -> Output {
        self.command(dir).args(args).output().expect("mhc")
    }

    fn run_with_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut child = self
            .command(self.path())
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("mhc");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .expect("write the requests");
        child.wait_with_output().expect("mhc output")
    }
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout")
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("stderr")
}

#[test]
fn the_memory_command_is_reachable_in_the_default_build() {
    let home = Home::new();
    let output = home.run(&["memory", "--help"]);
    assert!(
        output.status.success(),
        "status {:?} stderr {}",
        output.status.code(),
        stderr_of(&output)
    );
    let text = stdout_of(&output);
    for command in ["status", "search", "remember", "import-legacy"] {
        assert!(text.contains(command), "help omits {command}: {text}");
    }
}

#[test]
fn a_remembered_memory_is_found_by_a_later_search() {
    let home = Home::new();
    let remembered = home.run(&["memory", "remember", "the deploy key lives in the vault"]);
    assert!(
        remembered.status.success(),
        "remember failed: {}",
        stderr_of(&remembered)
    );
    assert!(stdout_of(&remembered).contains("Stored memory"));

    let found = home.run(&["memory", "search", "deploy key vault"]);
    assert!(
        found.status.success(),
        "search failed: {}",
        stderr_of(&found)
    );
    let text = stdout_of(&found);
    assert!(
        text.contains("vault"),
        "the memory just stored is not searchable: {text}"
    );
    assert!(!text.contains("No relevant memories found."));
}

#[test]
fn a_store_starts_empty_so_search_finds_nothing_before_a_remember() {
    let home = Home::new();
    let output = home.run(&["memory", "search", "anything at all"]);
    assert!(output.status.success(), "stderr {}", stderr_of(&output));
    assert!(
        stdout_of(&output).contains("No relevant memories found."),
        "a fresh store must not invent results: {}",
        stdout_of(&output)
    );
}

#[test]
fn the_store_survives_between_separate_processes() {
    let home = Home::new();
    home.run(&["memory", "remember", "the release tag is cut from main"]);
    let status = home.run(&["memory", "status"]);
    assert!(status.status.success(), "stderr {}", stderr_of(&status));
    let text = stdout_of(&status);
    assert!(!text.trim().is_empty(), "status printed nothing");
}

#[cfg(unix)]
#[test]
fn the_sync_commands_run_with_a_variable_that_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let home = Home::new();
    let output = home
        .command(home.path())
        .env("NOT_UTF8", std::ffi::OsStr::from_bytes(b"\xff"))
        .args(["memory", "sync-identities", "--json"])
        .output()
        .expect("mhc");
    assert!(output.status.success(), "stderr {}", stderr_of(&output));
    let listed: serde_json::Value = serde_json::from_str(&stdout_of(&output)).expect("json");
    assert_eq!(listed["identities"], serde_json::json!([]));
}

/// File systems of macOS take no such name.
#[cfg(target_os = "linux")]
#[test]
fn a_memory_home_that_is_not_utf8_is_the_store_that_is_used() {
    use std::os::unix::ffi::OsStrExt;
    let home = Home::new();
    let memory = home.path().join(std::ffi::OsStr::from_bytes(b"mem\xff"));
    let output = home
        .command(home.path())
        .env("MAHO_MEMORY_HOME", &memory)
        .args(["memory", "sync-identities", "--json"])
        .output()
        .expect("mhc");
    assert!(output.status.success(), "stderr {}", stderr_of(&output));
    assert!(memory.join("sync-machine.json").is_file());
    assert!(!home.path().join(".omo/memory").exists());
}

#[test]
fn a_remember_without_text_is_refused_rather_than_storing_an_empty_memory() {
    let home = Home::new();
    let output = home.run(&["memory", "remember"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr_of(&output).contains("usage: mhc memory remember"),
        "stderr {}",
        stderr_of(&output)
    );
}

#[test]
fn a_search_without_a_query_is_refused() {
    let home = Home::new();
    let output = home.run(&["memory", "search"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr_of(&output).contains("usage: mhc memory search"),
        "stderr {}",
        stderr_of(&output)
    );
}

fn json_lines(output: &Output) -> Vec<serde_json::Value> {
    stdout_of(output)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("a JSON line"))
        .collect()
}

const MCP_HANDSHAKE: &str = concat!(
    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
);

#[test]
fn the_legacy_memory_mcp_entry_serves_the_git_store_as_omo_memory() {
    let home = Home::new();
    let output = home.run_with_stdin(&["--omo-memory-mcp"], MCP_HANDSHAKE);
    assert!(output.status.success(), "stderr {}", stderr_of(&output));
    let replies = json_lines(&output);
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "omo-memory");
    let names: Vec<&str> = replies[1]["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(names, ["memory_apply_patch", "memory", "memory_search"]);
}

#[test]
fn the_plain_memory_mcp_entry_still_answers_as_mnemopi() {
    let home = Home::new();
    let output = home.run_with_stdin(&["--memory-mcp"], MCP_HANDSHAKE);
    assert!(output.status.success(), "stderr {}", stderr_of(&output));
    let replies = json_lines(&output);
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "mnemopi");
}

fn session_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                found.push(path);
            }
        }
    }
    found
}

#[test]
fn a_supervised_commit_msg_hook_passes_without_starting_a_session() {
    let home = Home::new();
    let output = home.run(&[
        "--memory-supervisor",
        "--memory-hook",
        "commit-msg",
        "/tmp/commit-message",
    ]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr {}",
        stderr_of(&output)
    );
    assert!(session_files(home.path()).is_empty());
}

#[test]
fn an_unknown_hook_stage_exits_with_a_usage_error() {
    let home = Home::new();
    let output = home.run(&["--memory-hook", "bogus"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr_of(&output).contains("usage: mhc"),
        "{}",
        stderr_of(&output)
    );
}

#[cfg(unix)]
fn git(home: &Home, dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?}");
}

#[cfg(unix)]
fn staged_repo(home: &Home, path: &str, text: &str) -> PathBuf {
    let repo = home.path().join("store");
    let target = repo.join(path);
    std::fs::create_dir_all(target.parent().expect("parent")).expect("dirs");
    git(home, &repo, &["init", "-q"]);
    std::fs::write(&target, text).expect("note");
    git(home, &repo, &["add", "--", path]);
    repo
}

#[cfg(unix)]
#[test]
fn the_pre_commit_hook_refuses_a_staged_note_without_a_description() {
    let home = Home::new();
    let repo = staged_repo(&home, "notes/release.md", "---\ntitle: x\n---\nbody\n");
    let output = home.run_in(&repo, &["--memory-hook", "pre-commit"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr {}",
        stderr_of(&output)
    );
    assert!(
        stderr_of(&output).contains("notes/release.md"),
        "{}",
        stderr_of(&output)
    );
}

#[cfg(unix)]
#[test]
fn the_pre_commit_hook_passes_a_valid_staged_note() {
    let home = Home::new();
    let repo = staged_repo(
        &home,
        "notes/release.md",
        "---\ndescription: How releases are cut\n---\nFrom main.\n",
    );
    let output = home.run_in(&repo, &["--memory-hook", "pre-commit"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr {}",
        stderr_of(&output)
    );
}

#[cfg(unix)]
#[test]
fn the_pre_commit_hook_refuses_a_staged_note_holding_a_key() {
    let home = Home::new();
    let repo = staged_repo(
        &home,
        "notes/release.md",
        "---\ndescription: Release key\n---\nsk-proj-abcdefghijklmnopqrstuvwxyz0123456789ABCD\n",
    );
    let output = home.run_in(&repo, &["--memory-hook", "pre-commit"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr {}",
        stderr_of(&output)
    );
}
