//! Structural code search, rewrite and rule scan tools (MIT, clean room; see `PROVENANCE.md` and
//! `docs/cleanroom/specs/ast-grep.md`).
//!
//! The `mhc-ast-grep` sibling binary serves three tools (`search`, `rewrite`, `scan`) as
//! newline-delimited JSON-RPC on stdio ([`server`]). They drive the external `ast-grep` program,
//! found by [`resolve`], with bounded output and time ([`exec`]). [`extension`] declares the server
//! lazily on the MCP client of the agent.

pub mod error;
pub mod exec;
pub mod extension;
pub mod hints;
pub mod params;
pub mod paths;
pub mod provision;
pub mod resolve;
pub mod schema;
pub mod server;
pub mod tools;

pub use error::{Phase, ToolError, ERROR_CODES};
pub use exec::{abort_channel, AbortHandle, AbortSignal};
pub use extension::{AstGrepExtension, SERVER_NAME};
pub use resolve::Toolchain;
pub use server::{
    handle_message, idle_timeout, run_cli, serve, Server, ServerOptions, ToolReply, USAGE,
};
pub use tools::Context;
