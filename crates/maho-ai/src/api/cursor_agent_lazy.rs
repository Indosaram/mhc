//! Port of senpi packages/ai/src/api/cursor-agent.lazy.ts.
// ported by todo 12
//!
//! The TS wrapper exists only to keep the Node-only HTTP/2 transport out of
//! browser/eager import graphs through a variable-specifier dynamic import;
//! Rust has no bundler to guard against, so this module is the direct
//! ProviderStreams entry point the lazy wrapper would have produced.

use std::sync::Arc;

use crate::api::lazy::FunctionStreams;
use crate::types::ProviderStreams;

use super::cursor_agent::{self, CursorDiscoveredModel, FetchCursorUsableModelsOptions};

pub use super::cursor_agent::{stream, stream_simple};

pub fn fetch_cursor_usable_models(
    options: FetchCursorUsableModelsOptions,
) -> impl std::future::Future<Output = Option<Vec<CursorDiscoveredModel>>> {
    cursor_agent::fetch_cursor_usable_models(options)
}

pub fn cursor_agent_api() -> Arc<dyn ProviderStreams> {
    FunctionStreams::shared(
        Arc::new(cursor_agent::stream),
        Arc::new(cursor_agent::stream_simple),
    )
}
