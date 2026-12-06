//! Module directory for senpi packages/ai/src/auth/oauth/.
// ported by todo 13

#[cfg(not(target_arch = "wasm32"))]
pub mod callback_server;
#[cfg(not(target_arch = "wasm32"))]
mod chatgpt_authorization_input;
#[cfg(not(target_arch = "wasm32"))]
pub mod chatgpt_subscription;
#[cfg(not(target_arch = "wasm32"))]
pub mod chatgpt_subscription_callback;
#[cfg(not(target_arch = "wasm32"))]
pub mod cursor;
pub mod device_code;
#[cfg(not(target_arch = "wasm32"))]
pub mod devin;
#[cfg(not(target_arch = "wasm32"))]
pub mod devin_callback;
#[cfg(not(target_arch = "wasm32"))]
pub mod devin_token;
pub mod github_copilot;
pub mod github_copilot_model_catalog;
#[cfg(not(target_arch = "wasm32"))]
pub mod kimi_coding;
#[cfg(not(target_arch = "wasm32"))]
pub mod kimi_identity;
pub mod kimi_region;
pub mod load;
#[cfg(not(target_arch = "wasm32"))]
pub mod loopback;
#[cfg(not(target_arch = "wasm32"))]
pub mod meta;
#[cfg(not(target_arch = "wasm32"))]
pub mod oauth_page;
#[cfg(not(target_arch = "wasm32"))]
pub mod openai_chatgpt;
pub mod openai_chatgpt_model_catalog;
#[cfg(not(target_arch = "wasm32"))]
pub mod openai_id_token;
#[cfg(not(target_arch = "wasm32"))]
pub mod openrouter;
pub mod pkce;
#[cfg(not(target_arch = "wasm32"))]
pub mod radius;
pub mod transport;
#[cfg(not(target_arch = "wasm32"))]
pub mod xai;
