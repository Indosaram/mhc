//! One schema per inbound RPC record type, and the validator built from it (senpi#4324).
//!
//! Exhaustive over [`crate::method_classes::RPC_METHOD_CLASS_ENTRIES`]. Unknown fields stay accepted,
//! as they are on the local connection, so additive fields keep working against older hosts. Typed
//! fields are bounded ([`RPC_INBOUND_LIMITS`]); the whole record is bounded by [`MAX_RPC_LINE_CHARACTERS`].

pub use maho_rpc_proto::method_classes_schema::*;
