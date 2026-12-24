//! Standalone `mhc-hand` binary serving `machine_op_v1` JSONL over stdin/stdout.
//!
//! This is not a sandbox: it only confines `fs.*` paths and the `bash.exec` working directory to
//! `--root`, and the commands themselves are unconfined. Run it inside an OS-level sandbox or
//! container.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use mhc_hand::{HandConfig, HandExecutor, serve_jsonl};

const USAGE: &str = "\
usage: mhc-hand [--root <dir>] [--timeout-ms <ms>] [--allow-env <KEY>]...

mhc-hand is not a sandbox: run it inside an OS-level sandbox or container.
Commands start from an empty environment plus this process's PATH, HOME, USER, LANG, LC_*,
TERM, TMPDIR and SHELL; each --allow-env passes one more variable of this process.";

fn parse_args() -> Result<HandConfig, String> {
    let mut root: Option<PathBuf> = None;
    let mut timeout_ms: Option<u64> = None;
    let mut passthrough: Vec<String> = Vec::new();

    let mut args = maho_support::utf8_args()?.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--root requires a directory path".to_owned())?;
                root = Some(PathBuf::from(value));
            }
            "--timeout-ms" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--timeout-ms requires a positive integer".to_owned())?;
                let parsed: u64 = raw
                    .parse()
                    .map_err(|_| format!("invalid --timeout-ms value '{raw}'"))?;
                if parsed == 0 {
                    return Err("--timeout-ms must be greater than 0".to_owned());
                }
                timeout_ms = Some(parsed);
            }
            "--allow-env" => {
                let key = args
                    .next()
                    .ok_or_else(|| "--allow-env requires a variable name".to_owned())?;
                passthrough.push(key);
            }
            "--help" | "-h" => {
                return Err(USAGE.to_owned());
            }
            other => {
                return Err(format!("unknown argument '{other}'"));
            }
        }
    }

    let workspace_root = match root {
        Some(dir) => dir,
        None => std::env::current_dir().map_err(|e| format!("failed reading cwd: {e}"))?,
    };
    let mut cfg = HandConfig::new(workspace_root);
    if let Some(ms) = timeout_ms {
        cfg.default_timeout = Duration::from_millis(ms);
    }
    cfg.env_passthrough = passthrough;
    Ok(cfg)
}

#[tokio::main]
async fn main() -> ExitCode {
    let config = match parse_args() {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    let executor = match HandExecutor::new(config) {
        Ok(exec) => Arc::new(exec),
        Err(err) => {
            eprintln!("mhc-hand initialization error: {err}");
            return ExitCode::from(1);
        }
    };

    if let Err(err) = serve_jsonl(executor, tokio::io::stdin(), tokio::io::stdout()).await {
        eprintln!("mhc-hand transport error: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}
