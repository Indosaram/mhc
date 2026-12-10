//! The entry points of `mhc ulw-loop`: usage text, routing and output rendering. The CLI runs
//! synchronously, loads no extension, starts no session and never reads model or auth config.

use crate::args::Args;
use crate::commands::{self, Ctx, Reply};
use crate::error::{UlwError, UlwResult};
use crate::gate::Surface;
use crate::scope::{SESSION_ENV_NAMES, resolve_session_id};
use crate::store::{LOCK_WAIT, SessionPaths};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

/// Env name that picks the quality-gate surface (`lazycodex` or `omo-senpi`).
pub const SURFACE_ENV: &str = "OMO_AGENT_TOOLKIT_SURFACE";

const SUBCOMMANDS: [&str; 10] = [
    "help",
    "create-goals",
    "status",
    "complete-goals",
    "checkpoint",
    "steer",
    "add-goal",
    "criteria",
    "record-evidence",
    "record-review-blockers",
];

/// One run of the CLI: the arguments after `ulw-loop`, the directory it works in, the few env
/// values it reads and optional standard input.
pub struct Invocation {
    pub args: Vec<String>,
    pub repo_root: PathBuf,
    pub env: HashMap<String, String>,
    pub stdin: Option<Result<String, String>>,
    pub lock_wait: Duration,
}

impl Invocation {
    /// An invocation with an empty environment and no standard input.
    pub fn new(repo_root: impl Into<PathBuf>, args: &[&str]) -> Self {
        Self {
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            repo_root: repo_root.into(),
            env: HashMap::new(),
            stdin: None,
            lock_wait: LOCK_WAIT,
        }
    }

    pub fn with_env(mut self, name: &str, value: &str) -> Self {
        self.env.insert(name.to_owned(), value.to_owned());
        self
    }

    pub fn with_stdin(mut self, text: &str) -> Self {
        self.stdin = Some(Ok(text.to_owned()));
        self
    }

    pub fn with_lock_wait(mut self, wait: Duration) -> Self {
        self.lock_wait = wait;
        self
    }

    fn from_process(args: &[String]) -> Result<Self, String> {
        let repo_root = std::env::current_dir()
            .map_err(|error| format!("cannot determine the working directory: {error}"))?;
        let mut env = HashMap::new();
        for name in SESSION_ENV_NAMES.into_iter().chain([SURFACE_ENV]) {
            if let Ok(value) = std::env::var(name) {
                env.insert(name.to_owned(), value);
            }
        }
        let stdin = args.iter().any(|arg| arg == "--from-stdin").then(|| {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map(|_| text)
                .map_err(|error| error.to_string())
        });
        Ok(Self {
            args: args.to_vec(),
            repo_root,
            env,
            stdin,
            lock_wait: LOCK_WAIT,
        })
    }
}

/// What a run printed and the exit code it ends with.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Outcome {
    fn printed(stdout: String) -> Self {
        Self {
            code: 0,
            stdout,
            stderr: String::new(),
        }
    }
}

/// The usage text.
pub fn usage() -> String {
    [
        "Usage: mhc ulw-loop <command> [flags]",
        "",
        "Commands:",
        "  help                    Show this usage.",
        "  create-goals            (--brief <text> | --brief-file <path> | --from-stdin | <words>...) [--codex-goal-mode aggregate|per_story] [--validation-batch-json <json-or-path>] [--force] [--json]",
        "  status                  [--json]",
        "  complete-goals          [--retry-failed] [--json]",
        "  checkpoint              --goal-id <id> --status complete|failed|blocked --evidence <text> [--codex-goal-json <json-or-path>] [--quality-gate-json <json-or-path>] [--no-advance] [--json]  |  [--goal-id <id>] --print-template [--json]",
        "  steer                   --kind <kind> --evidence <text> --rationale <text> [--source user_prompt_submit|finding|cli] [--idempotency-key <key>] [kind flags] [--json]  |  --proposals-json <json-or-path> [--json]",
        "  add-goal                --title <title> --objective <objective> [--json]",
        "  criteria                --goal-id <id> [--json]",
        "  record-evidence         --goal-id <id> --criterion-id <id> --status pass|fail|blocked --evidence <text> [--notes <text>] [--json]",
        "  record-review-blockers  --goal-id <id> --title <title> --objective <objective> --evidence <text> --codex-goal-json <json-or-path> [--json]",
        "",
        "Every command except help works on one session. Pass --session-id <id>, or set one of OMO_ULW_LOOP_SESSION_ID, CODEX_SESSION_ID, CODEX_THREAD_ID or PI_SESSION_ID; the state lives under .omo/ulw-loop/<id>/ and the shared .omo/ulw-loop root is never used implicitly.",
        "`status --json` reports currentAttemptDir, the directory where quality-gate artifacts belong.",
    ]
    .join("\n")
}

fn render_reply(reply: Reply, json_mode: bool) -> Outcome {
    let stdout = if json_mode {
        format!("{:#}\n", reply.json)
    } else {
        format!("{}\n", reply.text)
    };
    Outcome {
        code: reply.code,
        stdout,
        stderr: String::new(),
    }
}

fn render_error(error: &UlwError, json_mode: bool) -> Outcome {
    if json_mode {
        Outcome {
            code: 1,
            stdout: format!("{:#}\n", error.to_json()),
            stderr: String::new(),
        }
    } else {
        Outcome {
            code: 1,
            stdout: String::new(),
            stderr: format!("[ulw-loop] {}\n", error.message),
        }
    }
}

fn execute(invocation: &Invocation, word: &str, args: &Args) -> UlwResult<Reply> {
    let env = |name: &str| invocation.env.get(name).cloned();
    let sid = resolve_session_id(args, &env, &invocation.repo_root)?;
    let ctx = Ctx {
        paths: SessionPaths::new(&invocation.repo_root, &sid),
        surface: Surface::from_env(invocation.env.get(SURFACE_ENV).map(String::as_str)),
        lock_wait: invocation.lock_wait,
        stdin: invocation.stdin.as_ref(),
    };
    commands::dispatch(word, &ctx, args).unwrap_or_else(|| Err(unknown_subcommand(word)))
}

fn unknown_subcommand(word: &str) -> UlwError {
    UlwError::new(
        "ULW_LOOP_SUBCOMMAND_UNKNOWN",
        format!("unknown ulw-loop subcommand \"{word}\"; run `mhc ulw-loop help` for the list"),
    )
}

/// Runs the CLI in process and returns what it would print.
pub fn run_with(invocation: &Invocation) -> Outcome {
    let Some(word) = invocation.args.first().map(String::as_str) else {
        return Outcome::printed(format!("{}\n", usage()));
    };
    if matches!(word, "help" | "--help" | "-h") {
        return Outcome::printed(format!("{}\n", usage()));
    }
    let args = Args::new(&invocation.args[1..]);
    let json_mode = args.flag("json");
    if !SUBCOMMANDS.contains(&word) {
        let error = unknown_subcommand(word);
        if json_mode {
            return render_error(&error, true);
        }
        return Outcome {
            code: 1,
            stdout: String::new(),
            stderr: format!("[ulw-loop] {}\n{}\n", error.message, usage()),
        };
    }
    match execute(invocation, word, &args) {
        Ok(reply) => render_reply(reply, json_mode),
        Err(error) => render_error(&error, json_mode),
    }
}

/// The `mhc ulw-loop` entry point: runs against the process cwd and env, prints, and returns the
/// exit code.
pub fn run_cli(args: &[String]) -> i32 {
    let outcome = match Invocation::from_process(args) {
        Ok(invocation) => run_with(&invocation),
        Err(message) => Outcome {
            code: 1,
            stdout: String::new(),
            stderr: format!("[ulw-loop] {message}\n"),
        },
    };
    let mut code = outcome.code;
    let mut stdout = std::io::stdout().lock();
    let written = stdout
        .write_all(outcome.stdout.as_bytes())
        .and_then(|()| stdout.flush());
    if let Err(error) = written
        && error.kind() != std::io::ErrorKind::BrokenPipe
    {
        let _ = writeln!(
            std::io::stderr(),
            "[ulw-loop] could not write to stdout: {error}"
        );
        code = 1;
    }
    let _ = std::io::stderr().write_all(outcome.stderr.as_bytes());
    code
}
