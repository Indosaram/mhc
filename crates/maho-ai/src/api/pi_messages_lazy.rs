//! Port of senpi packages/ai/src/api/pi-messages.lazy.ts.

use std::sync::Arc;

use crate::api::lazy::lazy_api_with_functions;
use crate::api::pi_messages;
use crate::types::ProviderStreams;

pub fn pi_messages_api() -> Arc<dyn ProviderStreams> {
    lazy_api_with_functions(
        Arc::new(pi_messages::stream),
        Arc::new(pi_messages::stream_simple),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Context;

    #[tokio::test]
    async fn lazy_wrapper_forwards_to_the_concrete_module() {
        let api = pi_messages_api();
        let mut model = crate::models_generated::get_builtin_provider_models("anthropic")
            .expect("models")[0]
            .clone();
        model.provider = "radius".into();
        model.api = "pi-messages".into();
        let stream = api.stream(&model, &Context::default(), None);
        let message = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("bounded wait")
            .expect("result");
        assert_eq!(
            message.error_message.as_deref(),
            Some(format!("No API key provided for provider \"{}\"", model.provider).as_str())
        );
    }
}
