//! Port of aborted-error-label.ts.
#[derive(Debug, Clone, Copy)]
pub enum AgentAbortSource {
    User,
    System,
    Provider,
}
pub fn aborted_error_label(
    persisted: Option<&str>,
    attempt: usize,
    source: Option<AgentAbortSource>,
) -> String {
    match source {
        Some(AgentAbortSource::User) => return "Operation aborted".into(),
        Some(AgentAbortSource::System) => return "System operation aborted".into(),
        Some(AgentAbortSource::Provider) => {
            return persisted.unwrap_or("Provider request failed").into();
        }
        None => {}
    }
    if let Some(p) = persisted {
        static PROVIDER_RETRY: std::sync::LazyLock<Option<regex::Regex>> =
            std::sync::LazyLock::new(|| {
                regex::Regex::new(r"^Provider retry failed after \d+ attempts?$").ok()
            });
        let provider_retry = PROVIDER_RETRY.as_ref().is_some_and(|r| r.is_match(p));
        if matches!(
            p,
            "Operation aborted" | "System operation aborted" | "Provider request failed"
        ) || p.starts_with("Provider request failed:")
            || provider_retry
        {
            return p.into();
        }
        if let Some(n) = p
            .strip_prefix("Aborted after ")
            .and_then(|v| {
                v.strip_suffix(" retry attempts")
                    .or_else(|| v.strip_suffix(" retry attempt"))
            })
            .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()))
        {
            return format!(
                "Provider retry failed after {n} attempt{}",
                if n == "1" { "" } else { "s" }
            );
        }
    }
    if attempt > 0 {
        return format!(
            "Provider retry failed after {attempt} attempt{}",
            if attempt == 1 { "" } else { "s" }
        );
    }
    match persisted {
        Some(p) if p != "Request was aborted" => format!("Provider request failed: {p}"),
        _ => "Provider request failed".into(),
    }
}
pub fn aborted_message_for_rendering(
    message: &serde_json::Value,
    attempt: usize,
    source: Option<AgentAbortSource>,
) -> serde_json::Value {
    let mut rendered = message.clone();
    // A compaction pause or a stream-rule interruption is not a failure: its own text stands, live and
    // on replay (senpi#4172).
    if message
        .get("stopReason")
        .and_then(serde_json::Value::as_str)
        == Some("aborted")
        && !matches!(
            message
                .get("abortSource")
                .and_then(serde_json::Value::as_str),
            Some("compaction" | "stream_rule")
        )
    {
        rendered["errorMessage"] = serde_json::Value::String(aborted_error_label(
            message
                .get("errorMessage")
                .and_then(serde_json::Value::as_str),
            attempt,
            source,
        ));
    }
    rendered
}

/// The session stopped the turn on purpose, to compact (senpi#4172) or for a stream rule: its unrun
/// tool calls are not failures. Returns the result text those calls get, or `None` for any other turn.
pub fn unrun_after_own_stop(message: &maho_ai::types::AssistantMessage) -> Option<&'static str> {
    use maho_ai::types::{AbortSource, StopReason};
    if message.stop_reason != StopReason::Aborted {
        return None;
    }
    match message.abort_source? {
        AbortSource::Compaction => Some("Not run: paused to compact the conversation."),
        AbortSource::StreamRule => Some("Not run: a stream rule interrupted the output."),
        AbortSource::Provider => None,
    }
}
