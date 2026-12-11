//! The engine's own classification of every inbound RPC record (senpi#4319).
//!
//! A client that speaks for someone other than the local user (a forwarder, a remote viewer, an
//! automation) needs to know which records it may accept from that someone. The table lives here
//! and is exhaustive over all known inbound RPC record types. An entry is either a fixed class
//! or a versioned rule (a pure function of the record) when the class depends on its fields.
//!
//! At runtime a record the table does not classify (unknown type, non-string type, not an object)
//! is treated as more dangerous than every class: [`rpc_method_permitted`] refuses it whatever is
//! granted.

pub use maho_rpc_proto::method_classes::*;
