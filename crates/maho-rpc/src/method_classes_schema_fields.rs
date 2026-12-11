//! The bounded field schemas every inbound RPC record schema is built from (senpi#4324): ids, paths,
//! text and secrets by length, counts as non-negative integers, lists and free-form records by size.
//! The host's own limits are reused where it has them; the rest are named in [`RPC_INBOUND_LIMITS`].

pub use maho_rpc_proto::method_classes_schema_fields::*;
