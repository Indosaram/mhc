//! `mhc-lsp mcp` and the `lsp-daemon` alias as separate processes on stdio.
use serde_json::{Value, json};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const BOUND: Duration = Duration::from_secs(20);

struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Lines<BufReader<ChildStdout>>,
}

fn command(binary: &Path, args: &[&str], home: &Path) -> Command {
    let mut command = Command::new(binary);
    command
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("MHC_LSP_DAEMON", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

fn start(binary: &Path, args: &[&str], home: &Path) -> Session {
    let mut child = command(binary, args, home).spawn().expect("spawn mhc-lsp");
    let stdin = child.stdin.take();
    let stdout = BufReader::new(child.stdout.take().expect("stdout")).lines();
    Session {
        child,
        stdin,
        stdout,
    }
}

impl Session {
    async fn request(&mut self, message: Value) -> Value {
        let stdin = self.stdin.as_mut().expect("stdin open");
        let mut line = serde_json::to_vec(&message).expect("encode");
        line.push(b'\n');
        stdin.write_all(&line).await.expect("write");
        stdin.flush().await.expect("flush");
        let reply = tokio::time::timeout(BOUND, self.stdout.next_line())
            .await
            .expect("bounded reply")
            .expect("read")
            .expect("a reply line");
        serde_json::from_str(&reply).expect("json reply")
    }

    async fn close_and_wait(mut self) -> ExitStatus {
        drop(self.stdin.take());
        tokio::time::timeout(BOUND, self.child.wait())
            .await
            .expect("bounded exit")
            .expect("exit status")
    }
}

fn binary() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_mhc-lsp"))
}

#[tokio::test]
async fn given_mcp_mode_when_listing_tools_then_the_six_lsp_tools_are_served() {
    let home = tempfile::tempdir().expect("home");
    let mut session = start(binary(), &["mcp"], home.path());
    let init = session
        .request(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}))
        .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "mhc-lsp");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    let list = session
        .request(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(
        names,
        [
            "lsp_diagnostics",
            "lsp_goto_definition",
            "lsp_find_references",
            "lsp_symbols",
            "lsp_prepare_rename",
            "lsp_rename"
        ]
    );
    assert!(session.close_and_wait().await.success());
}

#[tokio::test]
async fn given_no_server_for_a_file_when_calling_diagnostics_then_the_result_is_an_error() {
    let home = tempfile::tempdir().expect("home");
    std::fs::write(home.path().join("a.unknownlang"), "x").expect("file");
    let mut session = start(binary(), &["mcp"], home.path());
    let reply = session
        .request(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "lsp_diagnostics", "arguments": {"filePath": "a.unknownlang"}
            }}),
        )
        .await;
    assert_eq!(reply["result"]["isError"], true);
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    assert!(text.contains(".unknownlang"), "{text}");
    assert!(session.close_and_wait().await.success());
}

#[tokio::test]
async fn given_an_unknown_method_when_requested_then_method_not_found_and_eof_exits_zero() {
    let home = tempfile::tempdir().expect("home");
    let mut session = start(binary(), &["mcp"], home.path());
    let reply = session
        .request(json!({"jsonrpc": "2.0", "id": 7, "method": "resources/list"}))
        .await;
    assert_eq!(reply["error"]["code"], -32601);
    let status = session.close_and_wait().await;
    assert_eq!(status.code(), Some(0));
}

#[tokio::test]
async fn given_the_lsp_daemon_name_when_started_without_arguments_then_it_serves_mcp() {
    let dir = tempfile::tempdir().expect("dir");
    let alias = dir
        .path()
        .join(format!("lsp-daemon{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(binary(), &alias).expect("copy binary");
    let mut session = start(&alias, &[], dir.path());
    let init = session
        .request(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}))
        .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "mhc-lsp");
    assert!(session.close_and_wait().await.success());

    let status = tokio::time::timeout(
        BOUND,
        command(binary(), &[], dir.path())
            .stdin(Stdio::null())
            .status(),
    )
    .await
    .expect("bounded exit")
    .expect("status");
    assert_eq!(status.code(), Some(2));
}
