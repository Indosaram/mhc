//! `#[wasm_bindgen]` FFI surface exported by `mhc_fx_wasm.wasm` for Cloudflare Workers,
//! Deno, Node.js, Browser WebWorkers, and Tauri WebViews.

use std::sync::Arc;

use maho_agent::durable::StoreSnapshot;
use maho_ext_ferryx_agent_state::StateSink;
use serde_json::Value;
use wasm_bindgen::prelude::*;

use crate::engine::{ADVERTISED_CAPABILITIES, FxEngineHost, FxEngineOptions, ModelDefaults};
use crate::tools::OutboundEmitter;

#[wasm_bindgen]
pub struct FxWasmHost {
    inner: Arc<FxEngineHost>,
}

#[wasm_bindgen]
impl FxWasmHost {
    #[wasm_bindgen(constructor)]
    pub fn new(on_jsonl_line: js_sys::Function, on_agent_state: Option<js_sys::Function>) -> Self {
        let emit_fn = SendJsCallback(on_jsonl_line);
        let emit: OutboundEmitter = Arc::new(move |record: Value| {
            let line = maho_rpc_proto::jsonl::serialize_json_line(&record)
                .map(|s| s.trim_end_matches('\n').to_owned())
                .unwrap_or_else(|_| record.to_string());
            emit_fn.call_str(&line);
        });

        let state_sink: Option<StateSink> = on_agent_state.map(|cb| {
            let state_fn = SendJsCallback(cb);
            let sink: StateSink = Arc::new(move |payload: Value| {
                state_fn.call_str(&payload.to_string());
            });
            sink
        });

        let options = FxEngineOptions {
            state_sink,
            ..FxEngineOptions::default()
        };

        Self {
            inner: FxEngineHost::new(emit, options),
        }
    }

    #[wasm_bindgen(js_name = configureDefaultModel)]
    pub fn configure_default_model(
        &self,
        provider: String,
        model_id: String,
        api: String,
        base_url: String,
        api_key: Option<String>,
    ) {
        self.inner.update_model_defaults(ModelDefaults {
            provider,
            model_id,
            api,
            base_url,
            api_key,
        });
    }

    #[wasm_bindgen(js_name = ingestLine)]
    pub fn ingest_line(&self, line: &str) {
        self.inner.ingest_line(line);
    }

    #[wasm_bindgen(js_name = exportSnapshot)]
    pub async fn export_snapshot(&self) -> Result<String, JsValue> {
        let snapshot = self
            .inner
            .export_snapshot()
            .await
            .map_err(|err| JsValue::from_str(&err.to_string()))?;
        serde_json::to_string(&snapshot).map_err(|err| JsValue::from_str(&err.to_string()))
    }

    #[wasm_bindgen(js_name = importSnapshot)]
    pub async fn import_snapshot(&self, snapshot_json: &str) -> Result<(), JsValue> {
        let snapshot: StoreSnapshot = serde_json::from_str(snapshot_json)
            .map_err(|err| JsValue::from_str(&err.to_string()))?;
        self.inner
            .import_snapshot(snapshot)
            .await
            .map_err(|err| JsValue::from_str(&err.to_string()))
    }

    #[wasm_bindgen(js_name = capabilitiesJson)]
    pub fn capabilities_json() -> String {
        serde_json::to_string(&ADVERTISED_CAPABILITIES).unwrap_or_else(|_| "[]".to_owned())
    }
}

struct SendJsCallback(js_sys::Function);

// SAFETY: `wasm32-unknown-unknown` without `+atomics` executes on a single JS isolate thread, so the
// wrapped function is never used from another thread.
#[allow(unsafe_code)]
unsafe impl Send for SendJsCallback {}

// SAFETY: as for `Send`: with one thread, no other thread can hold a `&SendJsCallback`.
#[allow(unsafe_code)]
unsafe impl Sync for SendJsCallback {}

impl SendJsCallback {
    fn call_str(&self, payload: &str) {
        let _ = self.0.call1(&JsValue::NULL, &JsValue::from_str(payload));
    }
}
