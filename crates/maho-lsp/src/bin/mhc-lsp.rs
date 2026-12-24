//! `mhc-lsp`: the shared language-server mux daemon used by mhc, and the LSP tools over MCP.
//!
//! `mhc-lsp mcp` serves the six LSP tools as a stdio MCP server; `mhc-lsp serve [--socket PATH]`
//! listens until idle; `mhc-lsp ping [--socket PATH]` exits 0 when a daemon answers;
//! `mhc-lsp socket` prints the default socket path. Installed as `lsp-daemon`, no argument means
//! `mcp` and `daemon` means `serve`.

use std::process::ExitCode;

const USAGE: &str =
    "usage: mhc-lsp mcp | serve [--socket PATH] | ping [--socket PATH] | socket | --version";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let program = maho_support::args_lossy().next().unwrap_or_default();
    let args = match maho_support::utf8_args() {
        Ok(args) => maho_lsp::mcp::alias_args(&maho_lsp::mcp::program_stem(&program), args),
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    match args.first().map(String::as_str) {
        Some("mcp") => run_mcp().await,
        Some("--version" | "-V") => {
            println!("mhc-lsp {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("serve" | "ping" | "socket") => daemon_command(&args).await,
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

async fn run_mcp() -> ExitCode {
    let server = match maho_lsp::mcp::McpServer::from_env() {
        Ok(server) => server,
        Err(error) => {
            eprintln!("mhc-lsp: {error}");
            return ExitCode::FAILURE;
        }
    };
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    match maho_lsp::mcp::serve(&server, stdin, tokio::io::stdout()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mhc-lsp: transport error: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(unix)]
async fn daemon_command(args: &[String]) -> ExitCode {
    use maho_lsp::daemon;
    match args.first().map(String::as_str) {
        Some("serve") => {
            let socket = daemon::socket_from_args(&args[1..]);
            let banner = daemon::ready_banner(&socket);
            match daemon::serve(&socket, daemon::DaemonOptions::default(), move || {
                println!("{banner}")
            })
            .await
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("mhc-lsp: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("ping") => {
            if daemon::ping(&daemon::socket_from_args(&args[1..])).await {
                println!("{}", daemon::PING_RESULT);
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        _ => {
            println!("{}", daemon::default_socket_path().display());
            ExitCode::SUCCESS
        }
    }
}

#[cfg(not(unix))]
async fn daemon_command(_args: &[String]) -> ExitCode {
    eprintln!(
        "mhc-lsp: the daemon is only available on unix; mhc spawns language servers directly here"
    );
    ExitCode::FAILURE
}
