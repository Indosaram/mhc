//! `bash.exec` on unix hosts: runs `bash -c` in its own process group, keeps at most
//! [`MAX_OUTPUT_BYTES`] of each output stream while draining the rest, and kills the whole group
//! when the op is dropped before the command finished.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;

use maho_process_env::env_scrub::{is_secret_key, scrub_secrets};
use maho_rpc_proto::machine_op::wire::OpOutcome;
use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::MAX_OUTPUT_BYTES;

const READ_CHUNK_BYTES: usize = 64 * 1024;

/// Variables of the hand's own environment that every command inherits, by exact name.
const INHERITED_ENV: [&str; 7] = ["PATH", "HOME", "USER", "LANG", "TERM", "TMPDIR", "SHELL"];
/// The locale family (`LC_ALL`, `LC_CTYPE`, ...) is inherited too.
const INHERITED_ENV_PREFIX: &str = "LC_";

/// Kills the whole process group of a `bash.exec` child when dropped while armed, so the
/// grandchildren of a cancelled or timed-out command (which keep its output pipes open) do not
/// outlive it.
struct ProcessGroupGuard {
    pgid: Option<Pid>,
}

impl ProcessGroupGuard {
    fn new(child_pid: Option<u32>) -> Self {
        // `process_group(0)` made the child the leader of a new group, so its pid is the group id.
        Self {
            pgid: child_pid
                .and_then(|pid| i32::try_from(pid).ok())
                .map(Pid::from_raw),
        }
    }

    fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        let Some(pgid) = self.pgid else {
            return;
        };
        match killpg(pgid, Signal::SIGKILL) {
            // The whole group already exited.
            Ok(()) | Err(Errno::ESRCH) => {}
            Err(err) => eprintln!("mhc-hand: failed to kill process group {pgid}: {err}"),
        }
    }
}

struct Capped {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Capped {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

/// Reads `reader` to its end but keeps only the first `limit` bytes. The rest is still read, and
/// dropped, so the writer never blocks on a full pipe.
async fn read_capped<R>(mut reader: R, limit: usize) -> std::io::Result<Capped>
where
    R: AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    let mut truncated = false;
    let mut chunk = vec![0u8; READ_CHUNK_BYTES];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            return Ok(Capped { bytes, truncated });
        }
        // `bytes` never holds more than `limit`, so this cannot underflow.
        let room = limit - bytes.len();
        truncated |= read > room;
        bytes.extend_from_slice(&chunk[..read.min(room)]);
    }
}

fn is_inherited(name: &str, passthrough: &[String]) -> bool {
    INHERITED_ENV.contains(&name)
        || name.starts_with(INHERITED_ENV_PREFIX)
        || passthrough.iter().any(|allowed| allowed == name)
}

/// The environment of a `bash.exec` command. It starts empty: of the hand's own (`host`)
/// environment only the allowlisted names and the names in `passthrough` (`--allow-env`) are
/// inherited. The request's `env_overlay` is added on top, and secret-looking names are scrubbed
/// from the result unless `passthrough` names them.
fn command_env(
    host: impl IntoIterator<Item = (String, String)>,
    env_overlay: &BTreeMap<String, String>,
    passthrough: &[String],
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = host
        .into_iter()
        .filter(|(name, _)| is_inherited(name, passthrough))
        .collect();
    env.extend(env_overlay.clone());
    scrub_secrets(&mut env, passthrough);
    env
}

/// Runs `command` with `bash -c` in `cwd`. The outcome is `applied`, carrying the exit code and
/// the captured output, whenever bash ran to completion.
pub(crate) async fn run(
    command: &str,
    cwd: &Path,
    env_overlay: &BTreeMap<String, String>,
    passthrough: &[String],
) -> OpOutcome {
    let env = command_env(maho_support::utf8_env(), env_overlay, passthrough);
    // The same rule for the variables whose value is not UTF-8, which `env` cannot hold.
    let non_utf8_env = maho_support::non_utf8_env(|name| {
        is_inherited(name, passthrough) && !is_secret_key(name, passthrough)
    });

    let mut cmd = Command::new("bash");
    cmd.process_group(0)
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .env_clear()
        .envs(non_utf8_env)
        .envs(&env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return OpOutcome::failed("spawn_failed", format!("failed spawning bash: {err}"));
        }
    };
    let mut group = ProcessGroupGuard::new(child.id());
    let stdout_pipe = child.stdout.take().expect("stdout is piped");
    let stderr_pipe = child.stderr.take().expect("stderr is piped");

    let (status, stdout, stderr) = match tokio::try_join!(
        child.wait(),
        read_capped(stdout_pipe, MAX_OUTPUT_BYTES),
        read_capped(stderr_pipe, MAX_OUTPUT_BYTES),
    ) {
        Ok(done) => done,
        Err(err) => {
            return OpOutcome::failed("spawn_failed", format!("failed waiting on bash: {err}"));
        }
    };
    group.disarm();

    let mut resp = Map::new();
    resp.insert("stdout".to_owned(), Value::String(stdout.text()));
    resp.insert("stderr".to_owned(), Value::String(stderr.text()));
    resp.insert("exitCode".to_owned(), json!(status.code().unwrap_or(-1)));
    resp.insert(
        "truncated".to_owned(),
        json!(stdout.truncated || stderr.truncated),
    );
    OpOutcome::applied(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(vars: &[(&str, &str)]) -> Vec<(String, String)> {
        vars.iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn command_env_inherits_only_the_allowlist() {
        let env = command_env(
            host(&[
                ("PATH", "/usr/bin"),
                ("HOME", "/home/hand"),
                ("USER", "hand"),
                ("LANG", "C.UTF-8"),
                ("LC_ALL", "C"),
                ("TERM", "xterm"),
                ("TMPDIR", "/tmp"),
                ("SHELL", "/bin/zsh"),
                ("SSH_AUTH_SOCK", "/run/agent.sock"),
                ("FOO", "bar"),
            ]),
            &BTreeMap::new(),
            &[],
        );

        assert_eq!(
            env.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "HOME", "LANG", "LC_ALL", "PATH", "SHELL", "TERM", "TMPDIR", "USER"
            ]
        );
    }

    #[test]
    fn command_env_adds_allowed_names_and_the_overlay_but_still_scrubs_secrets() {
        let overlay = BTreeMap::from([
            ("SAFE_LANE_TAG".to_owned(), "lane-ok".to_owned()),
            ("OPENAI_API_KEY".to_owned(), "sk-overlay".to_owned()),
        ]);
        let env = command_env(
            host(&[
                ("FOO", "bar"),
                ("GITHUB_TOKEN", "ghp-host"),
                ("NPM_TOKEN", "npm-host"),
            ]),
            &overlay,
            &["FOO".to_owned(), "GITHUB_TOKEN".to_owned()],
        );

        // Named with `--allow-env`: inherited, and a secret-looking name is kept.
        assert_eq!(env.get("FOO").map(String::as_str), Some("bar"));
        assert_eq!(
            env.get("GITHUB_TOKEN").map(String::as_str),
            Some("ghp-host")
        );
        // Not named: never inherited, secret or not.
        assert!(!env.contains_key("NPM_TOKEN"));
        // The overlay reaches the command, minus secret-looking names.
        assert_eq!(
            env.get("SAFE_LANE_TAG").map(String::as_str),
            Some("lane-ok")
        );
        assert!(!env.contains_key("OPENAI_API_KEY"));
    }

    #[tokio::test]
    async fn a_value_that_is_not_utf8_reaches_the_command_unless_its_name_is_scrubbed() {
        use maho_support::test_env::{has_not_utf8_variables, report_command};
        if !has_not_utf8_variables(concat!(
            module_path!(),
            "::a_value_that_is_not_utf8_reaches_the_command_unless_its_name_is_scrubbed"
        )) {
            return;
        }
        for (allowed, expected) in [
            (&[][..], "none|none"),
            (&["DATA".to_owned()][..], "data|none"),
        ] {
            let command = report_command("DATA", "DB_PASSWORD");
            let outcome = run(&command, Path::new("/"), &BTreeMap::new(), allowed).await;
            assert_eq!(outcome.response.expect("bash ran")["stdout"], expected);
        }
    }

    #[tokio::test]
    async fn read_capped_keeps_the_head_and_drains_the_rest() {
        // Several chunks, with the cap falling inside one of them.
        let limit = 3 * READ_CHUNK_BYTES + 5;
        let mut source = tokio::io::repeat(b'x')
            .take(u64::try_from(10 * READ_CHUNK_BYTES).expect("fits in u64"));

        let capped = read_capped(&mut source, limit).await.expect("read");

        assert_eq!(capped.bytes.len(), limit);
        assert!(
            capped.bytes.capacity() <= 2 * limit,
            "memory held must follow the cap, not the stream"
        );
        assert!(capped.truncated);
        assert_eq!(source.limit(), 0, "the reader must be drained to its end");
    }

    #[tokio::test]
    async fn read_capped_reports_truncation_only_when_bytes_were_dropped() {
        let exact = read_capped(&[7u8; 16][..], 16).await.expect("read");
        assert_eq!((exact.bytes.len(), exact.truncated), (16, false));

        let over = read_capped(&[7u8; 17][..], 16).await.expect("read");
        assert_eq!((over.bytes.len(), over.truncated), (16, true));
    }
}
