//! Port of `packages/coding-agent/src/modes/rpc/machine-op/wire.ts`.
//!
//! The `machine_op` record family (`senpi#6752`): the local relay host hands the engine the `run`
//! step of one device operation and gets back its `OpOutcome`, the relay host's own result shape.

pub use maho_rpc_proto::machine_op::wire::*;
