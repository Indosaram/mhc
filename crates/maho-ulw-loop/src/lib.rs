//! `mhc ulw-loop`: a session-scoped goal loop whose state lives under
//! `.omo/ulw-loop/<session-id>/` as immutable revision records plus materialized views.
//!
//! The CLI runs synchronously inside the `mhc` process before any extension or session is
//! loaded; [`run_cli`] is the entry point `maho-cli` dispatches to and [`run_with`] the
//! in-process form the tests drive.

pub mod args;
pub mod batches;
pub mod cli;
pub mod commands;
pub mod driver;
pub mod error;
pub mod evidence_ignore;
pub mod gate;
pub mod handoff;
pub mod model;
pub mod rules;
pub mod scope;
pub mod steer;
pub mod store;
pub mod tree;

pub use cli::{Invocation, Outcome, run_cli, run_with};
pub use error::UlwError;
