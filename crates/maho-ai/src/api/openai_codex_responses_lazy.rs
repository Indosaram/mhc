//! Port of senpi packages/ai/src/api/openai-codex-responses.lazy.ts.

use std::sync::Arc;

use crate::api::lazy::lazy_api_with_functions;
use crate::api::openai_codex_responses;
use crate::types::ProviderStreams;

/// `openAICodexResponsesApi`.
pub fn openai_codex_responses_api() -> Arc<dyn ProviderStreams> {
    lazy_api_with_functions(
        Arc::new(openai_codex_responses::stream),
        Arc::new(openai_codex_responses::stream_simple),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Context;

    #[tokio::test]
    async fn lazy_wrapper_forwards_to_the_concrete_module() {
        let api = openai_codex_responses_api();
        let mut model =
            crate::models_generated::get_builtin_provider_models("chatgpt-subscription")
                .expect("models")[0]
                .clone();
        model.api = "openai-codex-responses".into();
        let stream = api.stream(&model, &Context::default(), None);
        let message = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("bounded wait")
            .expect("result");
        assert_eq!(
            message.error_message.as_deref(),
            Some("No API key for provider: chatgpt-subscription")
        );
    }
}
