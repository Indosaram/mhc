//! Port of senpi packages/ai/src/utils/provider-diagnostic-sources.ts
//! (`anthropicProviderDiagnosticFromError`). The Rust SDK error carries no JS `Error`, so the
//! caller passes the HTTP status, the parsed body and a lookup over the response headers.

use serde_json::Value;

use crate::types::{ProviderDiagnostic, ProviderDiagnosticCategory};
use crate::utils::provider_diagnostic_vocabulary::{
    ProviderFailureFacts, classify_provider_failure,
};

/// Reads one response header by name.
pub type HeaderLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

fn header_number(headers: HeaderLookup<'_>, name: &str) -> f64 {
    // JS `Number(null)` is 0 and `Number("")` is 0; an unparsable value is NaN.
    match headers(name) {
        None => 0.0,
        Some(value) if value.trim().is_empty() => 0.0,
        Some(value) => value.trim().parse::<f64>().unwrap_or(f64::NAN),
    }
}

/// Anthropic HTTP error: classifies the status and the body's `error.type` (a non-string token
/// yields nothing). A classified usage limit may also carry its reset from Claude's unified
/// headers. Message and request id are never read.
pub fn anthropic_provider_diagnostic_from_error(
    status: Option<u16>,
    body: Option<&Value>,
    headers: Option<HeaderLookup<'_>>,
    now_ms: i64,
) -> Option<ProviderDiagnostic> {
    let code = match body
        .and_then(|body| body.get("error"))
        .filter(|error| error.is_object())
        .and_then(|error| error.get("type"))
    {
        None | Some(Value::Null) => None,
        Some(Value::String(code)) => Some(code.as_str()),
        Some(_) => return None,
    };
    if code.is_none() && status.is_none() {
        return None;
    }
    // senpi#8792: `anthropic-ratelimit-unified-status: rejected` on a 429 is the subscription usage
    // limit, which no same-account retry clears before its reset. The vocabulary's usage-limit
    // token makes it `quota`, so it passes revalidation; the header decides, never the message.
    let rejected = status == Some(429)
        && headers
            .and_then(|headers| headers("anthropic-ratelimit-unified-status"))
            .as_deref()
            == Some("rejected");
    let status_value = status.map(Value::from);
    let mut diagnostic = classify_provider_failure(ProviderFailureFacts {
        status: status_value.as_ref(),
        code: if rejected {
            Some("usage_limit_reached")
        } else {
            code
        },
    })?;
    if !matches!(
        diagnostic.category,
        ProviderDiagnosticCategory::Quota | ProviderDiagnosticCategory::RateLimit
    ) {
        return Some(diagnostic);
    }
    let Some(headers) = headers else {
        return Some(diagnostic);
    };
    let now = now_ms as f64;
    let mut resets: Vec<f64> = ["5h", "7d"]
        .iter()
        .filter_map(|window| {
            let utilization = header_number(
                headers,
                &format!("anthropic-ratelimit-unified-{window}-utilization"),
            );
            let reset = header_number(
                headers,
                &format!("anthropic-ratelimit-unified-{window}-reset"),
            ) * 1000.0;
            (utilization >= 1.0 && reset.is_finite() && reset > now).then_some(reset)
        })
        .collect();
    let overall = header_number(headers, "anthropic-ratelimit-unified-reset") * 1000.0;
    if rejected && overall.is_finite() && overall > now {
        resets.push(overall);
    }
    if let Some(latest) = resets.into_iter().reduce(f64::max) {
        diagnostic.resets_at = Some(latest as i64);
    }
    Some(diagnostic)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    fn rate_limit_body() -> Value {
        json!({ "type": "error", "error": { "type": "rate_limit_error", "message": "limited" } })
    }

    #[test]
    fn latest_exhausted_future_window_wins() {
        let headers = lookup(&[
            ("anthropic-ratelimit-unified-5h-utilization", "1"),
            ("anthropic-ratelimit-unified-5h-reset", "2000000000"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.4"),
            ("anthropic-ratelimit-unified-7d-reset", "2100000000"),
        ]);
        let out = anthropic_provider_diagnostic_from_error(
            Some(429),
            Some(&rate_limit_body()),
            Some(&headers),
            1_000,
        )
        .expect("diagnostic");
        assert_eq!(out.category, ProviderDiagnosticCategory::RateLimit);
        assert_eq!(out.resets_at, Some(2_000_000_000_000));
    }

    // senpi#8792: the subscription's usage limit, decided by the header, with the reset it names.
    #[test]
    fn a_429_with_unified_status_rejected_is_quota_with_the_unified_reset() {
        let headers = lookup(&[
            ("anthropic-ratelimit-unified-status", "rejected"),
            ("anthropic-ratelimit-unified-reset", "2000005400"),
        ]);
        for body in [Some(rate_limit_body()), Some(json!({})), None] {
            let out = anthropic_provider_diagnostic_from_error(
                Some(429),
                body.as_ref(),
                Some(&headers),
                1_000,
            )
            .expect("diagnostic");
            assert_eq!(out.category, ProviderDiagnosticCategory::Quota, "{body:?}");
            assert_eq!(out.http_status, Some(429));
            assert_eq!(out.resets_at, Some(2_000_005_400_000), "{body:?}");
        }
    }

    #[test]
    fn an_allowed_unified_status_stays_a_retryable_rate_limit() {
        let headers = lookup(&[
            ("anthropic-ratelimit-unified-status", "allowed_warning"),
            ("anthropic-ratelimit-unified-reset", "2000005400"),
        ]);
        let out = anthropic_provider_diagnostic_from_error(
            Some(429),
            Some(&rate_limit_body()),
            Some(&headers),
            1_000,
        )
        .expect("diagnostic");
        assert_eq!(out.category, ProviderDiagnosticCategory::RateLimit);
        assert_eq!(out.resets_at, None);
    }

    #[test]
    fn a_non_string_error_type_yields_nothing() {
        let body = json!({ "error": { "type": 7 } });
        assert!(
            anthropic_provider_diagnostic_from_error(Some(429), Some(&body), None, 1_000).is_none()
        );
    }
}
