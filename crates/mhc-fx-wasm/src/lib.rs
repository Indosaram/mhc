//! `mhc-fx-wasm`: Ferryx supervisor & cloud lane worker runtime compiled to `wasm32-unknown-unknown`.

pub mod engine;
pub mod memory;
pub mod provider;
pub mod tools;

#[cfg(target_arch = "wasm32")]
pub mod wasm_ffi;

pub use engine::{
    ADVERTISED_CAPABILITIES, FxEngineHost, FxEngineOptions, ModelDefaults, PROTOCOL_VERSION,
    SERVER_VERSION,
};
#[cfg(not(target_arch = "wasm32"))]
pub use engine::serve_jsonl_stream;
pub use memory::{MemoryReceipt, OwnerMemoryLedger, ReceiptStatus};
pub use provider::{
    AssistantTurn, ChatMessage, ChatRole, HttpSseProvider, ModelConfig, ModelProvider, ToolCallSpec,
    ToolDefinitionSpec, TokenUsage,
};
pub use tools::{JsonlRelayTransport, MachineOpTransport, compute_excluded_tools};
