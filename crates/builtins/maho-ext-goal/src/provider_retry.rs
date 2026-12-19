//! Port of senpi goal/provider-retry.ts.
use maho_agent::types::AgentMessage;
use maho_ai::types::ProviderDiagnosticCategory;

pub const PROVIDER_RETRY_BASE_MS: i64 = 15_000;
pub const PROVIDER_RETRY_CAP_MS: i64 = 30 * 60_000;
pub const PROVIDER_RETRY_WAKE_CAP_MS: i64 = 6 * 60 * 60_000;
const WAKE_MARGIN_MS: i64 = 1_000;
/// `setTimeout` fires at once for any delay above a signed 32-bit millisecond count; the wait stays under it.
const MAX_TIMER_DELAY_MS: i64 = 2_147_483_647;
/// Re-checks of a limit that never clears before the goal parks until input (senpi#4085).
pub const GOAL_LIMIT_WAIT_WAKE_LIMIT: u32 = 48;

fn iso_instant() -> Option<&'static regex::Regex> {
    static PATTERN: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| {
            regex::Regex::new(r"\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z\b").ok()
        })
        .as_ref()
}

/// Prefer a provider's structured usage reset, then its retry-after marker. Legacy pool guidance
/// falls back to the earliest future ISO instant in the error only. All values are epoch ms.
pub fn provider_retry_at(messages: &[AgentMessage], now: i64) -> Option<i64> {
    let failure = crate::last_assistant_message::last_assistant_message(messages);
    if let Some(diagnostic) = failure.and_then(|message| message.provider_diagnostic.as_ref())
        && matches!(
            diagnostic.category,
            ProviderDiagnosticCategory::Quota | ProviderDiagnosticCategory::RateLimit
        )
        && let Some(reset) = diagnostic.resets_at
        && reset > now
    {
        return Some(reset);
    }
    let text = failure
        .and_then(|message| message.error_message.as_deref())
        .unwrap_or("");
    if let Some(retry_after) =
        maho_ai::utils::retry_hint::parse_retry_after_ms_marker(text).filter(|ms| *ms > 0)
        && let Ok(retry_after) = i64::try_from(retry_after)
    {
        return Some(now.saturating_add(retry_after));
    }
    iso_instant()?
        .find_iter(text)
        .filter_map(|found| {
            found
                .as_str()
                .parse::<jiff::Timestamp>()
                .ok()
                .map(|at| at.as_millisecond())
        })
        .filter(|at| *at > now)
        .min()
}

/// The shortest wait before the `attempt`-th limit re-check: the provider backoff, 15 s doubling to 30 min.
pub fn limit_wait_floor_ms(attempt: u32) -> i64 {
    PROVIDER_RETRY_CAP_MS
        .min(PROVIDER_RETRY_BASE_MS.saturating_mul(1_i64 << (attempt.max(1) - 1).min(40)))
}

/// The turn ended on a provider refusing for a usage or rate limit, not on an outage (senpi#4085). An
/// OpenAI-compatible adapter reports a bare 429 as a status-only diagnostic (`unknown` + 429); that status is
/// still a limit.
pub fn is_limit_refusal(messages: &[AgentMessage]) -> bool {
    crate::last_assistant_message::last_assistant_message(messages)
        .and_then(|message| message.provider_diagnostic.as_ref())
        .is_some_and(|diagnostic| {
            matches!(
                diagnostic.category,
                ProviderDiagnosticCategory::RateLimit | ProviderDiagnosticCategory::Quota
            ) || (diagnostic.category == ProviderDiagnosticCategory::Unknown
                && diagnostic.http_status == Some(429))
        })
}

/// The wait before the one resume after an exhausted fallback ladder (senpi#3709). Unlike
/// `provider_retry_delay_ms` it is not capped at the wake cap: an earlier wake would only hit the same limits
/// again.
pub fn exhausted_ladder_resume_delay_ms(resume_at: i64, now: i64) -> i64 {
    MAX_TIMER_DELAY_MS.min(
        resume_at
            .saturating_sub(now)
            .max(0)
            .saturating_add(WAKE_MARGIN_MS),
    )
}

/// A stable per-session offset in [0, PROVIDER_RETRY_BASE_MS): FNV-1a over the session id's UTF-16 code units, so
/// sessions that failed together do not wake together after a restart.
fn restart_retry_spread_ms(session_id: &str) -> i64 {
    let mut hash: u32 = 0x811c_9dc5;
    for unit in session_id.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    i64::from(hash) % PROVIDER_RETRY_BASE_MS
}

/// The wait a restart re-arms for a run that ended on a provider error (senpi#7449): the backoff the failed run had
/// earned, measured from the failed answer, so the remainder is honoured rather than restarted. A backoff that already
/// ran out waits the wake margin, so the wake never runs during start, and every wait gains a per-session offset.
pub fn restart_provider_retry_delay_ms(
    failure: &std::sync::Arc<maho_ai::types::AssistantMessage>,
    attempts: u32,
    session_id: &str,
    now: i64,
) -> i64 {
    let failed_at = failure.timestamp;
    let messages = [AgentMessage::Llm(maho_ai::types::Message::Assistant(
        failure.clone(),
    ))];
    let backoff =
        provider_retry_delay_ms(attempts, provider_retry_at(&messages, failed_at), failed_at);
    let since_failure = if is_limit_refusal(&messages) {
        backoff.max(limit_wait_floor_ms(attempts))
    } else {
        backoff
    };
    WAKE_MARGIN_MS
        .max(failed_at.saturating_add(since_failure).saturating_sub(now))
        .saturating_add(restart_retry_spread_ms(session_id))
}

/// How long to wait before the `attempt`-th consecutive provider-recovery continuation.
pub fn provider_retry_delay_ms(attempt: u32, retry_at: Option<i64>, now: i64) -> i64 {
    if let Some(retry_at) = retry_at {
        return PROVIDER_RETRY_WAKE_CAP_MS.min(retry_at - now + WAKE_MARGIN_MS);
    }
    if attempt <= 1 {
        return 0;
    }
    PROVIDER_RETRY_CAP_MS.min(PROVIDER_RETRY_BASE_MS.saturating_mul(1_i64 << (attempt - 2).min(40)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delay_prefers_stated_time_then_backs_off() {
        assert_eq!(provider_retry_delay_ms(1, Some(10_000), 0), 11_000);
        assert_eq!(
            provider_retry_delay_ms(1, Some(i64::MAX / 4), 0),
            PROVIDER_RETRY_WAKE_CAP_MS
        );
        assert_eq!(provider_retry_delay_ms(1, None, 0), 0);
        assert_eq!(provider_retry_delay_ms(2, None, 0), PROVIDER_RETRY_BASE_MS);
        assert_eq!(
            provider_retry_delay_ms(3, None, 0),
            2 * PROVIDER_RETRY_BASE_MS
        );
        assert_eq!(provider_retry_delay_ms(30, None, 0), PROVIDER_RETRY_CAP_MS);
    }
    #[test]
    fn no_messages_means_no_retry_time() {
        assert_eq!(provider_retry_at(&[], 0), None);
    }

    // senpi#4085: every limit re-check waits at least the provider backoff, which doubles from 15 s to its cap.
    #[test]
    fn the_limit_wait_floor_doubles_from_the_backoff_base_to_its_cap() {
        assert_eq!(limit_wait_floor_ms(0), PROVIDER_RETRY_BASE_MS);
        assert_eq!(limit_wait_floor_ms(1), PROVIDER_RETRY_BASE_MS);
        assert_eq!(limit_wait_floor_ms(2), 2 * PROVIDER_RETRY_BASE_MS);
        assert_eq!(limit_wait_floor_ms(3), 4 * PROVIDER_RETRY_BASE_MS);
        assert_eq!(limit_wait_floor_ms(30), PROVIDER_RETRY_CAP_MS);
        assert_eq!(limit_wait_floor_ms(u32::MAX), PROVIDER_RETRY_CAP_MS);
    }

    // senpi#3709: the resume waits out the whole reset plus the margin; only the timer's own maximum clamps it.
    #[test]
    fn the_ladder_resume_waits_for_the_reset_without_the_wake_cap() {
        assert_eq!(exhausted_ladder_resume_delay_ms(10_000, 4_000), 7_000);
        let a_day = 24 * 60 * 60_000;
        assert!(a_day > PROVIDER_RETRY_WAKE_CAP_MS);
        assert_eq!(
            exhausted_ladder_resume_delay_ms(a_day, 0),
            a_day + WAKE_MARGIN_MS
        );
        // A reset that already passed still waits the margin, never a negative delay.
        assert_eq!(
            exhausted_ladder_resume_delay_ms(1_000, 9_000),
            WAKE_MARGIN_MS
        );
        assert_eq!(
            exhausted_ladder_resume_delay_ms(i64::MAX, 0),
            MAX_TIMER_DELAY_MS
        );
    }

    fn refused(
        category: ProviderDiagnosticCategory,
        http_status: Option<u16>,
    ) -> Vec<AgentMessage> {
        let mut assistant =
            maho_ai::providers::faux::faux_assistant_message("", Default::default());
        assistant.stop_reason = maho_ai::types::StopReason::Error;
        assistant.provider_diagnostic = Some(maho_ai::types::ProviderDiagnostic {
            category,
            http_status,
            code: None,
            evidence: maho_ai::types::ProviderDiagnosticEvidence::StructuredStatus,
            resets_at: None,
        });
        vec![AgentMessage::Llm(maho_ai::types::Message::Assistant(
            std::sync::Arc::new(assistant),
        ))]
    }

    // senpi#7449: the restart honours the remainder of the backoff the failed run had earned, never less than the
    // limit floor for a limit refusal, waits the margin once it ran out, and adds a stable per-session offset.
    #[test]
    fn a_restart_waits_out_the_remaining_backoff_plus_a_stable_per_session_offset() {
        // The value upstream's `restartRetrySpreadMs("s")` returns.
        let spread = restart_retry_spread_ms("s");
        assert_eq!(spread, 14_362);
        assert_eq!(restart_retry_spread_ms("t"), 6_267);
        let failure = |category, resets_at| {
            let mut messages = refused(category, Some(429));
            let AgentMessage::Llm(maho_ai::types::Message::Assistant(assistant)) = &mut messages[0]
            else {
                unreachable!()
            };
            let assistant = std::sync::Arc::make_mut(assistant);
            assistant.timestamp = 1_000;
            if let Some(diagnostic) = assistant.provider_diagnostic.as_mut() {
                diagnostic.resets_at = resets_at;
            }
            std::sync::Arc::new(assistant.clone())
        };
        // A named reset an hour after the failure: the remainder of that hour plus the margin, from the failure.
        let reset = failure(
            ProviderDiagnosticCategory::RateLimit,
            Some(1_000 + 3_600_000),
        );
        assert_eq!(
            restart_provider_retry_delay_ms(&reset, 1, "s", 2_000),
            3_600_000 + spread
        );
        // A limit refusal with no reset waits at least the limit floor; an outage's first retry was immediate.
        let limit = failure(ProviderDiagnosticCategory::RateLimit, None);
        assert_eq!(
            restart_provider_retry_delay_ms(&limit, 1, "s", 2_000),
            PROVIDER_RETRY_BASE_MS - 1_000 + spread
        );
        let outage = failure(ProviderDiagnosticCategory::ProviderUnavailable, None);
        assert_eq!(
            restart_provider_retry_delay_ms(&outage, 1, "s", 2_000),
            WAKE_MARGIN_MS + spread
        );
        // A backoff that ran out while the host was down waits only the margin.
        assert_eq!(
            restart_provider_retry_delay_ms(&limit, 1, "s", 10_000_000),
            WAKE_MARGIN_MS + spread
        );
    }

    // senpi#4085 `isLimitRefusal`: a usage or rate limit, including a bare 429, is not an outage.
    #[test]
    fn only_a_usage_or_rate_limit_refusal_is_a_limit_wait() {
        for category in [
            ProviderDiagnosticCategory::RateLimit,
            ProviderDiagnosticCategory::Quota,
        ] {
            assert!(is_limit_refusal(&refused(category, Some(429))));
        }
        assert!(is_limit_refusal(&refused(
            ProviderDiagnosticCategory::Unknown,
            Some(429)
        )));
        assert!(!is_limit_refusal(&refused(
            ProviderDiagnosticCategory::Unknown,
            Some(500)
        )));
        assert!(!is_limit_refusal(&refused(
            ProviderDiagnosticCategory::Unknown,
            None
        )));
        for category in [
            ProviderDiagnosticCategory::ProviderUnavailable,
            ProviderDiagnosticCategory::Network,
            ProviderDiagnosticCategory::Auth,
        ] {
            assert!(!is_limit_refusal(&refused(category, Some(429))));
        }
        assert!(!is_limit_refusal(&[]));
    }
}
