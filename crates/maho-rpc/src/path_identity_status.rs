//! Port of senpi `packages/coding-agent/src/modes/rpc/path-identity-status.ts`.
//!
//! What `mhc host status` says about the path identity resolver: `not_started` until a worker
//! has published its first mount snapshot, `ready` after it, or `unavailable` with why the
//! worker could not start.

pub use maho_rpc_proto::path_identity_status::*;
