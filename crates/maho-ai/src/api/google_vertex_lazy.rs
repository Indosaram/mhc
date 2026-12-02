//! Port of senpi packages/ai/src/api/google-vertex.lazy.ts.

use std::sync::Arc;

use crate::api::google_vertex;
use crate::api::lazy::lazy_api_with_functions;
use crate::types::ProviderStreams;

pub fn google_vertex_api() -> Arc<dyn ProviderStreams> {
    lazy_api_with_functions(
        Arc::new(google_vertex::stream),
        Arc::new(google_vertex::stream_simple),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Context;

    #[tokio::test]
    async fn lazy_wrapper_forwards_to_the_concrete_module() {
        let api = google_vertex_api();
        let mut model = crate::models_generated::get_builtin_provider_models("google")
            .expect("models")[0]
            .clone();
        model.api = "google-vertex".into();
        model.provider = "google-vertex".into();
        let stream = api.stream(&model, &Context::default(), None);
        let message = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("bounded wait")
            .expect("result");
        assert!(
            message
                .error_message
                .as_deref()
                .is_some_and(|message| message.starts_with("Vertex AI requires a project ID.")),
            "{:?}",
            message.error_message
        );
    }
}
