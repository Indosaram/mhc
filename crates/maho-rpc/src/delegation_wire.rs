//! Port of senpi `packages/coding-agent/src/modes/rpc/delegation-wire.ts`.
//!
//! The answers the delegated-connection gate gives (`senpi#5632`, `senpi#4249` R-1b d1): an ordinary
//! response in the router's error shape, or, for a private presenter record on a delegated
//! connection, the private reply shape `handleMcpForm` writes.

pub use maho_rpc_proto::delegation_wire::*;
