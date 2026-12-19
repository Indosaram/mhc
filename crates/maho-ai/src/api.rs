//! Module directory for senpi packages/ai/src/api/.
// ported by todo 10

pub mod anthropic_cache_breakpoints;
pub mod anthropic_messages;
pub mod anthropic_messages_lazy;
pub mod anthropic_request_shape_log;
pub mod anthropic_thinking_binding;
pub mod anthropic_tool_pairs;
pub mod anthropic_tool_references;
pub mod azure_openai_responses;
pub mod azure_openai_responses_lazy;
#[cfg(not(target_arch = "wasm32"))]
pub mod bedrock_converse_stream;
#[cfg(not(target_arch = "wasm32"))]
pub mod bedrock_converse_stream_lazy;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod bedrock_producer_capture_tests;
pub mod chatgpt_usage_limit;
pub mod cloudflare;
pub mod cloudflare_ai_binding;
pub mod cloudflare_workers_ai_system_one_lazy;
pub mod constrained_sampling;
pub mod context_room;
#[cfg(not(target_arch = "wasm32"))]
pub mod cursor_agent;
#[cfg(not(target_arch = "wasm32"))]
pub mod cursor_agent_lazy;
#[cfg(not(target_arch = "wasm32"))]
pub mod cursor_conversation_rotation;
#[cfg(not(target_arch = "wasm32"))]
pub mod cursor_task_args;
#[cfg(not(target_arch = "wasm32"))]
pub mod devin_agent;
#[cfg(not(target_arch = "wasm32"))]
pub mod devin_agent_lazy;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod devin_agent_producer_capture_tests;
pub mod github_copilot_endpoint;
pub mod github_copilot_headers;
pub mod google_generative_ai;
pub mod google_generative_ai_lazy;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod google_interleave_capture_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod google_producer_capture_tests;
pub mod google_shared;
#[cfg(not(target_arch = "wasm32"))]
pub mod google_vertex;
pub mod google_vertex_env;
#[cfg(not(target_arch = "wasm32"))]
pub mod google_vertex_lazy;
pub mod lazy;
pub mod mistral_conversations;
pub mod mistral_conversations_lazy;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod mistral_producer_capture_tests;
pub mod openai_client_auth;
pub mod openai_codex_responses;
pub mod openai_codex_responses_lazy;
pub mod openai_completions;
pub use openai_completions::github_copilot_errors;
pub mod openai_completions_lazy;
#[cfg(not(target_arch = "wasm32"))]
pub mod openai_images;
#[cfg(not(target_arch = "wasm32"))]
pub mod openai_images_edit;
#[cfg(not(target_arch = "wasm32"))]
pub mod openai_images_lazy;
pub mod openai_images_params;
#[cfg(not(target_arch = "wasm32"))]
pub mod openai_images_result;
pub mod openai_prompt_cache;
pub mod openai_responses;
pub use crate::openai_responses_compat::allowed_tools as openai_responses_allowed_tools;
pub mod openai_responses_lazy;
pub mod openai_responses_shared;
mod openai_responses_siwc;
pub mod openai_responses_unissued_reasoning;
pub use openai_responses_shared::openai_responses_prompt_cache;
#[cfg(not(target_arch = "wasm32"))]
pub mod openrouter_images;
#[cfg(not(target_arch = "wasm32"))]
pub mod openrouter_images_lazy;
pub mod pi_messages;
pub mod pi_messages_lazy;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod pi_messages_producer_capture_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod producer_capture_native_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod producer_capture_tests;
pub mod responses_completion_grace;
pub mod simple_options;
pub mod transform_messages;
pub mod typesafe_system_one_lazy;
pub mod warm_prompt_cache;
pub mod websocket_liveness;
pub mod websocket_transport_failure;

// --- Native-only OS-process / cloud-SDK API unsupported stubs on wasm32 ---

#[cfg(target_arch = "wasm32")]
fn unsupported_native_api(
    api_id: &'static str,
) -> std::sync::Arc<dyn crate::types::ProviderStreams> {
    struct Unsupported(&'static str);
    impl crate::types::ProviderStreams for Unsupported {
        fn stream(
            &self,
            model: &crate::types::Model,
            _context: &crate::types::Context,
            _options: Option<crate::types::StreamOptions>,
        ) -> crate::types::AssistantMessageEventStream {
            crate::utils::lazy::error_stream(
                model,
                &format!("API '{}' requires a native OS host transport", self.0),
            )
        }

        fn stream_simple(
            &self,
            model: &crate::types::Model,
            context: &crate::types::Context,
            options: Option<crate::types::SimpleStreamOptions>,
        ) -> crate::types::AssistantMessageEventStream {
            self.stream(model, context, options.map(|o| o.stream))
        }
    }
    std::sync::Arc::new(Unsupported(api_id))
}

#[cfg(target_arch = "wasm32")]
fn unsupported_native_images(model: &crate::types::ImagesModel) -> crate::types::AssistantImages {
    crate::types::AssistantImages {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        output: Vec::new(),
        response_id: None,
        usage: None,
        background: None,
        stop_reason: crate::types::ImagesStopReason::Error,
        error_message: Some("Image generation API requires a native OS host".to_owned()),
        provider_diagnostic: None,
        timestamp: crate::wasm_rt::now_ms(),
    }
}

#[cfg(target_arch = "wasm32")]
fn unsupported_native_images_api() -> std::sync::Arc<dyn crate::types::ProviderImages> {
    struct UnsupportedImages;
    impl crate::types::ProviderImages for UnsupportedImages {
        fn generate_images<'a>(
            &'a self,
            model: &'a crate::types::ImagesModel,
            _context: &'a crate::types::ImagesContext,
            _options: Option<crate::types::ImagesOptions>,
        ) -> crate::types::BoxFuture<'a, Result<crate::types::AssistantImages, String>> {
            Box::pin(async move { Ok(unsupported_native_images(model)) })
        }
    }
    std::sync::Arc::new(UnsupportedImages)
}

#[cfg(target_arch = "wasm32")]
pub mod google_vertex {
    use crate::types::ProviderEnv;
    use crate::utils::provider_env::get_provider_env_value;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct GoogleAuthOptions {
        pub key_filename: String,
    }

    pub fn build_google_auth_options(env: Option<&ProviderEnv>) -> Option<GoogleAuthOptions> {
        let key_filename = get_provider_env_value("GOOGLE_APPLICATION_CREDENTIALS", env)?;
        Some(GoogleAuthOptions { key_filename })
    }
}

#[cfg(target_arch = "wasm32")]
pub mod google_vertex_lazy {
    use crate::types::ProviderStreams;
    use std::sync::Arc;
    pub fn google_vertex_api() -> Arc<dyn ProviderStreams> {
        super::unsupported_native_api("google-vertex")
    }
}

#[cfg(target_arch = "wasm32")]
pub mod bedrock_converse_stream_lazy {
    use crate::types::ProviderStreams;
    use std::sync::Arc;
    pub fn bedrock_converse_stream_api() -> Arc<dyn ProviderStreams> {
        super::unsupported_native_api("bedrock-converse-stream")
    }
}

#[cfg(target_arch = "wasm32")]
pub mod cursor_agent {
    pub mod r#gen;
    pub mod types;

    use crate::types::{
        AssistantMessageEventStream, Context, Model, SimpleStreamOptions, StreamOptions,
    };
    use crate::utils::abort::AbortSignal;

    #[derive(Debug, Clone)]
    pub struct CursorDiscoveredModel {
        pub id: String,
        pub name: String,
        pub reasoning: bool,
        pub input: Vec<String>,
        pub context_window: u64,
        pub max_tokens: u64,
        pub cursor_max_mode: bool,
    }

    #[derive(Debug, Clone)]
    pub struct FetchCursorUsableModelsOptions {
        pub api_key: String,
        pub base_url: Option<String>,
        pub timeout_ms: Option<u64>,
        pub signal: Option<AbortSignal>,
    }

    pub async fn fetch_cursor_usable_models(
        _options: FetchCursorUsableModelsOptions,
    ) -> Option<Vec<CursorDiscoveredModel>> {
        None
    }

    pub fn stream(
        model: &Model,
        context: &Context,
        options: Option<StreamOptions>,
    ) -> AssistantMessageEventStream {
        super::unsupported_native_api("cursor-agent").stream(model, context, options)
    }

    pub fn stream_simple(
        model: &Model,
        context: &Context,
        options: Option<SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        super::unsupported_native_api("cursor-agent").stream_simple(model, context, options)
    }
}

#[cfg(target_arch = "wasm32")]
pub mod cursor_agent_lazy {
    use super::cursor_agent::{CursorDiscoveredModel, FetchCursorUsableModelsOptions};
    use crate::types::ProviderStreams;
    use std::sync::Arc;

    pub fn fetch_cursor_usable_models(
        options: FetchCursorUsableModelsOptions,
    ) -> impl std::future::Future<Output = Option<Vec<CursorDiscoveredModel>>> {
        super::cursor_agent::fetch_cursor_usable_models(options)
    }

    pub fn cursor_agent_api() -> Arc<dyn ProviderStreams> {
        super::unsupported_native_api("cursor-agent")
    }
}

#[cfg(target_arch = "wasm32")]
pub mod devin_agent {
    pub mod paths;

    pub mod discovery {
        use crate::types::Model;
        use crate::utils::abort::AbortSignal;

        pub struct DevinDiscoveryOptions<'a> {
            pub api_key: Option<&'a str>,
            pub base_url: Option<&'a str>,
            pub timeout_ms: Option<u64>,
            pub signal: Option<&'a AbortSignal>,
            pub client: &'a reqwest::Client,
        }

        pub async fn fetch_devin_models(
            _options: &DevinDiscoveryOptions<'_>,
        ) -> Option<Vec<Model>> {
            None
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub mod devin_agent_lazy {
    use crate::types::ProviderStreams;
    use std::sync::Arc;

    pub fn devin_agent_api() -> Arc<dyn ProviderStreams> {
        super::unsupported_native_api("devin-agent")
    }
}

#[cfg(target_arch = "wasm32")]
pub mod openai_images {
    use crate::types::{AssistantImages, ImagesContext, ImagesModel, ImagesOptions};

    pub async fn generate_images(
        model: &ImagesModel,
        _context: &ImagesContext,
        _options: Option<ImagesOptions>,
    ) -> AssistantImages {
        super::unsupported_native_images(model)
    }
}

#[cfg(target_arch = "wasm32")]
pub mod openrouter_images {
    use crate::types::{AssistantImages, ImagesContext, ImagesModel, ImagesOptions};

    pub async fn generate_images(
        model: &ImagesModel,
        _context: &ImagesContext,
        _options: Option<ImagesOptions>,
    ) -> AssistantImages {
        super::unsupported_native_images(model)
    }
}

#[cfg(target_arch = "wasm32")]
pub mod openai_images_lazy {
    use crate::types::{
        AssistantImages, ImagesContext, ImagesModel, ImagesOptions, ProviderImages,
    };
    use std::sync::Arc;

    pub async fn generate_openai_images(
        model: &ImagesModel,
        _context: &ImagesContext,
        _options: Option<ImagesOptions>,
    ) -> AssistantImages {
        super::unsupported_native_images(model)
    }

    pub fn openai_images_api() -> Arc<dyn ProviderImages> {
        super::unsupported_native_images_api()
    }
}

#[cfg(target_arch = "wasm32")]
pub mod openrouter_images_lazy {
    use crate::types::{
        AssistantImages, ImagesContext, ImagesModel, ImagesOptions, ProviderImages,
    };
    use std::sync::Arc;

    pub async fn generate_openrouter_images(
        model: &ImagesModel,
        _context: &ImagesContext,
        _options: Option<ImagesOptions>,
    ) -> AssistantImages {
        super::unsupported_native_images(model)
    }

    pub fn openrouter_images_api() -> Arc<dyn ProviderImages> {
        super::unsupported_native_images_api()
    }
}
