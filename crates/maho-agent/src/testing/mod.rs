//! Test support modules (`testing/` in senpi `packages/agent/src/testing`).

#[cfg(not(target_arch = "wasm32"))]
pub mod win32_sim;
