//! Port of senpi packages/ai/src/api/azure-openai-responses.lazy.ts.

use std::sync::Arc;

use crate::api::azure_openai_responses;
use crate::api::lazy::lazy_api_with_functions;
use crate::types::ProviderStreams;

pub fn azure_openai_responses_api() -> Arc<dyn ProviderStreams> {
    lazy_api_with_functions(
        Arc::new(azure_openai_responses::stream),
        Arc::new(azure_openai_responses::stream_simple),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Context;

    #[tokio::test]
    async fn lazy_wrapper_forwards_to_the_concrete_module() {
        let api = azure_openai_responses_api();
        let mut model = crate::models_generated::get_builtin_provider_models("openai")
            .expect("models")[0]
            .clone();
        model.api = "azure-openai-responses".into();
        let stream = api.stream(&model, &Context::default(), None);
        let message = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("bounded wait")
            .expect("result");
        assert_eq!(
            message.error_message.as_deref(),
            Some("No API key for provider: openai")
        );
    }
}
