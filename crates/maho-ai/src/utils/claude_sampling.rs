//! Port of senpi packages/ai/src/utils/claude-sampling.ts.

/// Claude models that reject sampling parameters (non-default `temperature` or `top_p`, any
/// `top_k`) with a 400: Opus 4.7 and later, Sonnet 5.5 and Haiku 5.5 (senpi#2892, senpi#2928).
/// Matched by id on every route, so the Anthropic catalog rows and the OpenAI-compatible gateway
/// rows (OpenRouter, Venice, OpenGateway) agree.
pub fn rejects_sampling_params(model_id: &str) -> bool {
    let id = model_id.to_lowercase();
    [
        "opus-4-7",
        "opus-4.7",
        "opus-4-8",
        "opus-4.8",
        "opus-5",
        "opus.5",
        "sonnet-5-5",
        "sonnet-5.5",
        "haiku-5-5",
        "haiku-5.5",
    ]
    .iter()
    .any(|marker| id.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::rejects_sampling_params;

    #[test]
    fn claude_models_that_reject_sampling_match_on_every_route() {
        for id in [
            "claude-opus-4-7",
            "anthropic/claude-opus-4.7",
            "claude-opus-5-5",
            "anthropic/claude-sonnet-5.5",
            "claude-haiku-5-5",
        ] {
            assert!(rejects_sampling_params(id), "{id}");
        }
        for id in [
            "claude-opus-4-6",
            "anthropic/claude-sonnet-4.6",
            "claude-sonnet-5",
            "gpt-5.5",
        ] {
            assert!(!rejects_sampling_params(id), "{id}");
        }
    }
}
