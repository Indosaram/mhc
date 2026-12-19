//! Port of senpi `packages/coding-agent/src/modes/interactive/provider-wait-status.ts`.
//!
//! senpi#4608: the working line while the active provider request receives no bytes reads
//! `waiting for provider · 23s silent`, counted up from the `provider_wait` session event until the event clears
//! it. ADAPTATION: senpi re-renders on a one-second interval; the working line here is formatted on every frame,
//! so the wait is stored as its start and this formats it for the frame's clock.

/// The working-line text for a provider wait that began at `silent_since` (epoch ms), at `now_ms`.
pub fn provider_wait_message(silent_since: i64, now_ms: i64) -> String {
    let silent_seconds = now_ms.saturating_sub(silent_since).max(0) / 1000;
    format!("waiting for provider \u{b7} {silent_seconds}s silent")
}

#[cfg(test)]
mod tests {
    use super::provider_wait_message;

    #[test]
    fn counts_whole_seconds_since_the_last_byte() {
        assert_eq!(
            provider_wait_message(1_000, 24_999),
            provider_wait_message(1_000, 24_000)
        );
        assert_ne!(
            provider_wait_message(1_000, 24_000),
            provider_wait_message(1_000, 25_000)
        );
        assert_eq!(
            provider_wait_message(10_000, 5_000),
            provider_wait_message(10_000, 10_000)
        );
    }
}
