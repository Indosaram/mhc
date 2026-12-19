//! Port of the run-limit bookkeeping in senpi `packages/coding-agent/src/core/agent-session.ts`
//! (`_runLimitResets`, `_runLimitFailure`, `_runFallbackExhausted`, `_takeRunFallbackExhaustion`).

use maho_ai::types::{AssistantMessage, ProviderDiagnosticCategory};
use maho_ext_api::{AgentSessionEvent, FallbackExhausted};

use super::limit_reset::limit_reset_at;
use super::usage_limit::usage_limit_scope;

/// What the current run's provider failures said about limits, consumed once per settle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunLimit {
    pub resets: Vec<i64>,
    pub failure: bool,
    pub fallback_exhausted: bool,
}

impl RunLimit {
    /// agent-session.ts agent_end: a provider error records the reset it names, and a usage limit,
    /// a named reset or a quota/rate-limit diagnostic marks the run as limited (senpi#8792).
    pub fn observe_provider_error(&mut self, message: &AssistantMessage, wall_now: i64) {
        let reset_at = limit_reset_at(message, wall_now);
        if let Some(reset_at) = reset_at {
            self.resets.push(reset_at);
        }
        self.failure |= reset_at.is_some()
            || usage_limit_scope(message).is_some()
            || message
                .provider_diagnostic
                .as_ref()
                .is_some_and(|diagnostic| {
                    matches!(
                        diagnostic.category,
                        ProviderDiagnosticCategory::Quota | ProviderDiagnosticCategory::RateLimit
                    )
                });
    }

    /// agent-session.ts `_emit`: a spent fallback ladder marks the run exhausted, and a usage limit no chain
    /// governs (`retry_fallback_unavailable`, senpi#8758) is exhausted on a limit by definition: nothing can take
    /// the turn, so the run settles as exhausted and a goal waits for the reset.
    pub fn observe_event(&mut self, event: &AgentSessionEvent) {
        match event {
            AgentSessionEvent::RetryFallbackExhausted { .. } => self.fallback_exhausted = true,
            AgentSessionEvent::RetryFallbackUnavailable { .. } => {
                self.fallback_exhausted = true;
                self.failure = true;
            }
            _ => {}
        }
    }

    /// `_takeRunFallbackExhaustion` (senpi#3709): a run whose fallback ladder ran out on a limit
    /// failure reports the soonest upcoming reset, else the latest known one. Consumed once.
    pub fn take_fallback_exhaustion(&mut self, now: i64) -> Option<FallbackExhausted> {
        let run = std::mem::take(self);
        if !run.fallback_exhausted || !run.failure {
            return None;
        }
        let upcoming = run.resets.iter().copied().filter(|at| *at > now).min();
        Some(FallbackExhausted {
            resume_at: upcoming.or_else(|| run.resets.iter().copied().max()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::types::{ProviderDiagnostic, ProviderDiagnosticEvidence, StopReason};

    fn failure(category: ProviderDiagnosticCategory, resets_at: Option<i64>) -> AssistantMessage {
        let mut message = AssistantMessage {
            credential_served_recently: None,
            content: vec![],
            api: "anthropic-messages".into(),
            provider: "anthropic".into(),
            model: "claude-sonnet-4-6".into(),
            response_model: None,
            response_id: None,
            thinking_level: None,
            provider_thinking_level: None,
            diagnostics: None,
            usage: Default::default(),
            stop_reason: StopReason::Error,
            stop_details: None,
            deferred: None,
            error_message: Some("Rate limited".into()),
            error_cause: None,
            provider_diagnostic: None,
            abort_source: None,
            failure_source: None,
            raw_stop_reason: None,
            end_turn: None,
            prompt_cache_diagnostics: None,
            prompt_cache_breakpoint: None,
            timing: None,
            timestamp: 0,
        };
        message.provider_diagnostic = Some(ProviderDiagnostic {
            category,
            http_status: Some(429),
            code: None,
            evidence: ProviderDiagnosticEvidence::StructuredCode,
            resets_at,
        });
        message
    }

    #[test]
    fn a_quota_diagnostic_marks_the_run_limited_with_its_reset() {
        let mut run = RunLimit::default();
        run.observe_provider_error(
            &failure(ProviderDiagnosticCategory::Quota, Some(2_000_000_000_000)),
            1_000,
        );
        assert!(run.failure);
        assert_eq!(run.resets, [2_000_000_000_000]);
    }

    #[test]
    fn an_outage_leaves_the_run_unlimited() {
        let mut run = RunLimit::default();
        run.observe_provider_error(
            &failure(ProviderDiagnosticCategory::ProviderUnavailable, None),
            1_000,
        );
        assert_eq!(run, RunLimit::default());
    }

    #[test]
    fn exhaustion_reports_the_soonest_upcoming_reset_once() {
        let mut run = RunLimit {
            resets: vec![500, 3_000, 2_000],
            failure: true,
            fallback_exhausted: true,
        };
        assert_eq!(
            run.take_fallback_exhaustion(1_000),
            Some(FallbackExhausted {
                resume_at: Some(2_000)
            })
        );
        assert_eq!(run.take_fallback_exhaustion(1_000), None);

        let mut passed = RunLimit {
            resets: vec![500, 700],
            failure: true,
            fallback_exhausted: true,
        };
        assert_eq!(
            passed.take_fallback_exhaustion(1_000),
            Some(FallbackExhausted {
                resume_at: Some(700)
            })
        );
        let mut outage = RunLimit {
            resets: vec![],
            failure: false,
            fallback_exhausted: true,
        };
        assert_eq!(outage.take_fallback_exhaustion(1_000), None);
    }

    // senpi#3709 / #8758: the spent ladder and the unavailable chain are what set the run's exhausted flag.
    #[test]
    fn a_spent_ladder_or_an_unavailable_chain_marks_the_run_exhausted() {
        let mut ladder = RunLimit::default();
        ladder.observe_event(&AgentSessionEvent::RetryFallbackExhausted {
            chain_key: "anthropic/claude-sonnet-4-6".into(),
            last_error: "429 Rate limited".into(),
        });
        // A spent ladder alone is not a limit: an outage-only exhaustion keeps ordinary provider recovery.
        assert_eq!(
            ladder,
            RunLimit {
                fallback_exhausted: true,
                ..Default::default()
            }
        );
        assert_eq!(ladder.take_fallback_exhaustion(1_000), None);

        let mut unavailable = RunLimit::default();
        unavailable.observe_event(&AgentSessionEvent::RetryFallbackUnavailable {
            model: "anthropic/claude-sonnet-4-6".into(),
            error: "usage limit reached".into(),
            reset_at: None,
        });
        assert_eq!(
            unavailable,
            RunLimit {
                failure: true,
                fallback_exhausted: true,
                ..Default::default()
            }
        );
        // No reset was collected: the run still settles exhausted, without a resume time.
        assert_eq!(
            unavailable.take_fallback_exhaustion(1_000),
            Some(FallbackExhausted { resume_at: None })
        );

        let mut other = RunLimit::default();
        other.observe_event(&AgentSessionEvent::AgentIdle);
        assert_eq!(other, RunLimit::default());
    }
}
