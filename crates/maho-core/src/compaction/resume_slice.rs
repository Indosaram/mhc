//! The cut search of senpi's resume slice planner (`planResumeSlice` and
//! `planAtEarliestFittingUserTurn` in the builtin compaction extension's `resume-slice.ts`,
//! senpi#3447 and #1873). senpi's agent-session.ts imports that planner. maho-core cannot depend on
//! `maho-ext-compaction`, so the planner there and `AgentSession::reduce_for_switch_target` share
//! this search, each previewing a slice its own way, and the token charging both use.
use serde_json::Value;

use crate::compaction::compaction::{
    estimate_tokens, estimate_tokens_resident, find_cut_point, find_cut_point_resident,
};
use crate::session_resident_store::ResidentStringStore;

/// The least a resume slice keeps, in charged tokens: a window with less than this left after its
/// fixed overhead gets no slice (senpi `MIN_KEEP_TOKENS`).
const MIN_KEEP_TOKENS: f64 = 1_024.0;

/// senpi `chargeContextTokens`: live context tokens at `token_scale` reported tokens per estimated
/// token (senpi#3447). A compaction or branch summary is written fresh and its estimate is about
/// right, so only the other messages take the reported ratio.
pub fn charge_context_tokens(messages: &[Value], token_scale: f64) -> u64 {
    let parts = context_token_parts(messages);
    (parts.summary_tokens as f64 + parts.other_tokens as f64 * token_scale).ceil() as u64
}

pub(crate) fn charge_context_tokens_resident(
    messages: &[Value],
    token_scale: f64,
    store: &ResidentStringStore,
) -> u64 {
    let parts = context_token_parts_resident(messages, store);
    (parts.summary_tokens as f64 + parts.other_tokens as f64 * token_scale).ceil() as u64
}

/// The per-message estimate of a context, split into summaries and everything else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextTokenParts {
    pub summary_tokens: u64,
    pub other_tokens: u64,
}

/// senpi `contextTokenParts`.
pub fn context_token_parts(messages: &[Value]) -> ContextTokenParts {
    let mut parts = ContextTokenParts {
        summary_tokens: 0,
        other_tokens: 0,
    };
    for message in messages {
        let tokens = estimate_tokens(message);
        if matches!(
            message["role"].as_str(),
            Some("compactionSummary" | "branchSummary")
        ) {
            parts.summary_tokens += tokens;
        } else {
            parts.other_tokens += tokens;
        }
    }
    parts
}

pub(crate) fn context_token_parts_resident(
    messages: &[Value],
    store: &ResidentStringStore,
) -> ContextTokenParts {
    let mut parts = ContextTokenParts {
        summary_tokens: 0,
        other_tokens: 0,
    };
    for message in messages {
        let tokens = estimate_tokens_resident(message, store);
        if matches!(
            message["role"].as_str(),
            Some("compactionSummary" | "branchSummary")
        ) {
            parts.summary_tokens += tokens;
        } else {
            parts.other_tokens += tokens;
        }
    }
    parts
}

/// senpi `planResumeSlice`'s search with its preview step injected: the smallest reduction of
/// `entries` (from `boundary` on) whose slice fits. `plan_at` makes the plan for the slice that
/// starts at an entry index, `None` when that slice does not fit; it may push a preview entry onto
/// the list it is handed, but must pop it again.
///
/// `keep_budget` is what the window leaves the kept context, in tokens charged at `token_scale`
/// reported tokens per estimated token. The cut targets are per-message estimates, so it is
/// converted; the first target is the whole budget and each next one half of the last, down to the
/// least a slice keeps. `find_cut_point` keeps the entry that crosses its budget, so halving never
/// drops one oldest turn larger than the whole budget (senpi#3447): the earliest user turn whose
/// slice fits is the fallback.
pub fn plan_resume_slice_with<T>(
    entries: &mut Vec<Value>,
    boundary: usize,
    keep_budget: f64,
    token_scale: f64,
    plan_at: impl FnMut(&mut Vec<Value>, usize) -> Option<T>,
) -> Option<T> {
    plan_resume_slice_impl(entries, boundary, keep_budget, token_scale, None, plan_at)
}

pub(crate) fn plan_resume_slice_resident_with<T>(
    entries: &mut Vec<Value>,
    boundary: usize,
    keep_budget: f64,
    token_scale: f64,
    store: &ResidentStringStore,
    plan_at: impl FnMut(&mut Vec<Value>, usize) -> Option<T>,
) -> Option<T> {
    plan_resume_slice_impl(
        entries,
        boundary,
        keep_budget,
        token_scale,
        Some(store),
        plan_at,
    )
}

fn plan_resume_slice_impl<T>(
    entries: &mut Vec<Value>,
    boundary: usize,
    keep_budget: f64,
    token_scale: f64,
    store: Option<&ResidentStringStore>,
    mut plan_at: impl FnMut(&mut Vec<Value>, usize) -> Option<T>,
) -> Option<T> {
    if keep_budget < MIN_KEEP_TOKENS {
        return None;
    }
    let to_estimate = |tokens: f64| (tokens / token_scale).floor();
    let min_target = to_estimate(MIN_KEEP_TOKENS).max(1.0);
    let mut target = to_estimate(keep_budget);
    let mut last_cut = None;
    while target >= min_target {
        let cut = match store {
            Some(store) => find_cut_point_resident(
                entries.as_slice(),
                boundary,
                entries.len(),
                target as i64,
                store,
            ),
            None => find_cut_point(entries.as_slice(), boundary, entries.len(), target as i64),
        }
        .first_kept_entry_index;
        if last_cut != Some(cut) {
            last_cut = Some(cut);
            if let Some(plan) = plan_at(entries, cut) {
                return Some(plan);
            }
        }
        target = (target / 2.0).floor();
    }
    let user_turns = resume_slice_user_turns(entries.as_slice(), boundary);
    plan_at_earliest_fitting_user_turn(&user_turns, |cut| plan_at(entries, cut))
}

/// The user turns after `boundary` a resume slice may start at once `find_cut_point` has found no
/// cut that fits. `find_cut_point` keeps the entry that crosses its budget, so a single oldest turn
/// larger than the whole budget is never dropped by halving that budget; a cut at a user turn is
/// always boundary-safe. A cut must keep a completed assistant reply: reducing the conversation to
/// only the request that just failed is no repair (#1873), so a turn after the last completed reply
/// is not offered.
pub fn resume_slice_user_turns(entries: &[Value], boundary: usize) -> Vec<usize> {
    let Some(last_completed_reply) = entries.iter().rposition(|entry| {
        message_entry_role(entry) == Some("assistant")
            && !matches!(
                entry["message"]["stopReason"].as_str(),
                Some("error" | "aborted")
            )
    }) else {
        return Vec::new();
    };
    (boundary + 1..last_completed_reply)
        .filter(|&index| message_entry_role(&entries[index]) == Some("user"))
        .collect()
}

/// senpi `planAtEarliestFittingUserTurn`'s search over `resume_slice_user_turns`: the kept context
/// only shrinks as the cut moves later, so the earliest user turn whose slice fits is found by
/// binary search (senpi#3447). `plan_at` makes the plan for a slice that starts at an entry index,
/// `None` when that slice does not fit.
pub fn plan_at_earliest_fitting_user_turn<T>(
    user_turns: &[usize],
    mut plan_at: impl FnMut(usize) -> Option<T>,
) -> Option<T> {
    let (mut low, mut high) = (0, user_turns.len());
    let mut best = None;
    while low < high {
        let middle = low + (high - low) / 2;
        match plan_at(user_turns[middle]) {
            Some(plan) => {
                best = Some(plan);
                high = middle;
            }
            None => low = middle + 1,
        }
    }
    best
}

fn message_entry_role(entry: &Value) -> Option<&str> {
    if entry["type"] != "message" {
        return None;
    }
    entry["message"]["role"].as_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_non_summary_messages_take_the_token_scale() {
        let summary = json!({"role": "compactionSummary", "summary": "s ".repeat(400), "tokensBefore": 1, "timestamp": 1});
        let branch = json!({"role": "branchSummary", "summary": "b ".repeat(200), "fromId": "a", "timestamp": 2});
        let user = json!({"role": "user", "content": "u ".repeat(600), "timestamp": 3});
        let messages = [summary.clone(), branch.clone(), user.clone()];
        let summary_tokens = estimate_tokens(&summary) + estimate_tokens(&branch);
        let other_tokens = estimate_tokens(&user);
        assert!(summary_tokens > 0 && other_tokens > 0);
        assert_eq!(
            context_token_parts(&messages),
            ContextTokenParts {
                summary_tokens,
                other_tokens
            }
        );
        // Scale 1 charges the plain estimate.
        assert_eq!(
            charge_context_tokens(&messages, 1.0),
            summary_tokens + other_tokens
        );
        assert_eq!(
            charge_context_tokens(&messages, 2.5),
            summary_tokens + (other_tokens as f64 * 2.5).ceil() as u64
        );
    }
}
