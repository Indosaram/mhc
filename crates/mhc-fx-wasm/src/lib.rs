//! `mhc-fx-wasm`: Ferryx supervisor & cloud lane worker runtime compiled to `wasm32-unknown-unknown`,
//! powered directly by `maho-agent` (`run_agent_loop` + `durable::SessionStore`) and `maho-ai`.

pub mod engine;
pub mod memory;
pub mod tools;

#[cfg(target_arch = "wasm32")]
pub mod wasm_ffi;

#[cfg(not(target_arch = "wasm32"))]
pub use engine::serve_jsonl_stream;
pub use engine::{
    ADVERTISED_CAPABILITIES, FxEngineHost, FxEngineOptions, ModelDefaults, PROTOCOL_VERSION,
    SERVER_VERSION,
};
pub use memory::{MemoryReceipt, OwnerMemoryLedger, ReceiptStatus};
pub use tools::{JsonlRelayTransport, MachineOpTransport, compute_excluded_tools};
