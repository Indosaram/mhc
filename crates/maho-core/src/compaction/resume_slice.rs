//! The user-turn fallback of senpi's resume slice planner (`planAtEarliestFittingUserTurn` in the
//! builtin compaction extension's `resume-slice.ts`, senpi#3447 and #1873). senpi's agent-session.ts
//! imports that planner. maho-core cannot depend on `maho-ext-compaction`, so the planner there and
//! `AgentSession::reduce_for_switch_target` share this half.
use serde_json::Value;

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
