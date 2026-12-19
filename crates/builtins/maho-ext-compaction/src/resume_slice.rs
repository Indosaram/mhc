use crate::model_usability_budget::ModelUsabilityBudgetProjection;
use maho_core::{
    compaction::{
        compaction::find_cut_point,
        resume_slice::{
            charge_context_tokens, plan_at_earliest_fitting_user_turn, resume_slice_user_turns,
        },
    },
    session_manager::build_session_context,
};
use serde_json::{Value, json};
pub const RESUME_SLICE_SCHEMA: &str = "senpi.compaction.resume-slice.v1";
pub const RESUME_SLICE_ORIGIN: &str = "resume-admission";
const PREVIEW_ENTRY_ID: &str = "__senpi_resume_slice_preview__";
const CHECKPOINT_MARKER: &str = "[Resume recovery checkpoint]\nThe restored conversation was larger than this model's context window, so older context was reduced without any provider request.\nThe complete transcript is still recorded in the session file. Continue from the retained messages and treat omitted details as unknown.";
#[derive(Clone, Debug, PartialEq)]
pub struct ResumeSlicePlan {
    pub first_kept_entry_id: String,
    pub summary: String,
    pub tokens_before: f64,
    pub tokens_after: f64,
    pub dropped_entries: usize,
}
pub fn resume_slice_notice(plan: &ResumeSlicePlan) -> String {
    format!(
        "Restored context of {} tokens exceeded this model's window, so older context was reduced to {} tokens before the first prompt. The full transcript is preserved in the session file.",
        plan.tokens_before, plan.tokens_after
    )
}
fn latest_compaction(entries: &[Value]) -> Option<(usize, &Value)> {
    entries
        .iter()
        .enumerate()
        .rev()
        .find(|(_, e)| e.get("type").and_then(Value::as_str) == Some("compaction"))
}
fn build_slice_summary(entries: &[Value]) -> String {
    // JS `trim`: ECMAScript whitespace (U+FEFF yes, U+0085 no), not Rust's Unicode White_Space.
    let carried = latest_compaction(entries)
        .and_then(|(_, e)| e.get("summary").and_then(Value::as_str))
        .map(maho_ai::utils::js::trim)
        .filter(|s| !s.is_empty());
    let Some(carried) = carried else {
        return CHECKPOINT_MARKER.into();
    };
    let note = "\n[Earlier checkpoint truncated]";
    // JS `slice` over UTF-16 units; a split surrogate pair decodes to U+FFFD, still one unit.
    let bounded = if carried.encode_utf16().count() <= 8000 {
        carried.into()
    } else {
        format!(
            "{}{note}",
            String::from_utf16_lossy(
                &carried
                    .encode_utf16()
                    .take(8000 - note.encode_utf16().count())
                    .collect::<Vec<_>>()
            )
        )
    };
    format!("{CHECKPOINT_MARKER}\n\nEarlier checkpoint:\n{bounded}")
}
/// `token_scale` is senpi's `ResumeSliceInput.tokenScale` (senpi#3447): provider-reported tokens
/// per estimated token. The projection's live context is in reported tokens, so every per-message
/// measure is charged at this scale before it is compared with the window; 1 charges the estimate.
///
/// Twin: `AgentSession::reduce_for_switch_target` in maho-core, which cannot depend on this crate,
/// runs this same search inline and is what production calls. The cut targets (`to_estimate`,
/// `min_target`, the halving walk) and the charged fit must change in both places.
pub fn plan_resume_slice(
    entries: &[Value],
    projection: &ModelUsabilityBudgetProjection,
    token_scale: f64,
) -> Option<ResumeSlicePlan> {
    let overhead = projection.system_prompt_tokens
        + projection.active_tool_schema_tokens
        + projection.output_reserve_tokens
        + projection.compaction_reserve_tokens
        + projection.speculation_lead_tokens
        + projection.safety_margin_tokens;
    let keep_budget = projection.context_window - overhead;
    if keep_budget < 1024.0 {
        return None;
    }
    let to_estimate = |tokens: f64| (tokens / token_scale).floor();
    let previous = latest_compaction(entries);
    let boundary = previous.map_or(0, |(i, e)| {
        entries
            .iter()
            .position(|candidate| candidate.get("id") == e.get("firstKeptEntryId"))
            .unwrap_or(i + 1)
    });
    let summary = build_slice_summary(entries);
    let plan_at = |first_kept_index: usize| -> Option<ResumeSlicePlan> {
        let id = entries
            .get(first_kept_index)
            .and_then(|e| e.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())?;
        let mut preview = entries.to_vec();
        let mut entry = json!({"type":"compaction","id":PREVIEW_ENTRY_ID,"parentId":entries.last().and_then(|e|e.get("id")),"timestamp":"1970-01-01T00:00:00.000Z","summary":summary,"firstKeptEntryId":id,"tokensBefore":projection.live_context_tokens,"fromHook":false});
        // The appended slice pins the session's first user message (oh-my-openagent#9570), so its preview counts it.
        // DIVERGENCE(senpi resume-slice.ts): upstream's preview omits the pin; see `pinned_brief_field`.
        if let Some(brief) = maho_core::session_brief::pinned_brief_field(entries, id) {
            entry["firstUserMessage"] = brief;
        }
        preview.push(entry);
        let after = charge_context_tokens(
            &build_session_context(&preview, Some(PREVIEW_ENTRY_ID)).messages,
            token_scale,
        ) as f64;
        (after + overhead <= projection.context_window).then(|| ResumeSlicePlan {
            first_kept_entry_id: id.into(),
            summary: summary.clone(),
            tokens_before: projection.live_context_tokens,
            tokens_after: after,
            dropped_entries: first_kept_index.saturating_sub(boundary),
        })
    };
    let mut measured = None;
    let min_target = to_estimate(1024.0).max(1.0);
    let mut target = to_estimate(keep_budget);
    while target >= min_target {
        let cut = find_cut_point(entries, boundary, entries.len(), target as i64);
        if measured != Some(cut.first_kept_entry_index) {
            measured = Some(cut.first_kept_entry_index);
            if let Some(plan) = plan_at(cut.first_kept_entry_index) {
                return Some(plan);
            }
        }
        target = (target / 2.0).floor();
    }
    let user_turns = resume_slice_user_turns(entries, boundary);
    plan_at_earliest_fitting_user_turn(&user_turns, plan_at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_core::compaction::compaction::estimate_tokens;
    use maho_core::session_manager::SessionManager;

    fn projection_for(
        context_window: f64,
        live_context_tokens: f64,
    ) -> ModelUsabilityBudgetProjection {
        ModelUsabilityBudgetProjection {
            model: "m".into(),
            context_window,
            live_context_tokens,
            system_prompt_tokens: 0.0,
            active_tool_schema_tokens: 0.0,
            output_reserve_tokens: 0.0,
            compaction_reserve_tokens: 0.0,
            speculation_lead_tokens: 0.0,
            safety_margin_tokens: 0.0,
            safety_margin_profile: "test",
            required_tokens: live_context_tokens,
            shortfall_tokens: live_context_tokens - context_window,
            usable: false,
            admission: crate::model_usability_budget::ModelUsabilityAdmission::Resume,
            verdict: crate::model_usability_budget::ModelUsabilityVerdict::FitsAfterCompaction,
            post_compaction_required_tokens: 0.0,
            compaction_required_tokens: 0.0,
        }
    }

    /// Text the estimator counts as `count` tokens; the spaces keep it from reading as a base64 run.
    fn tokens(count: usize) -> String {
        "w ".repeat(count * 2)
    }

    fn user(text: &str) -> Value {
        json!({"role": "user", "content": text, "timestamp": 1})
    }

    fn reply(text: &str, stop_reason: &str) -> Value {
        json!({"role": "assistant", "content": [{"type": "text", "text": text}],
            "provider": "p", "model": "m", "stopReason": stop_reason, "timestamp": 2})
    }

    /// The entries an in-memory session records for `messages`, in order.
    fn recorded(messages: &[Value]) -> Vec<Value> {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        for message in messages {
            manager.append_message(message.clone());
        }
        manager.entries()
    }

    #[test]
    fn carried_summary_trims_ecmascript_whitespace_only() {
        let entries =
            [json!({"type":"compaction","id":"c","summary":"\u{feff} kept\u{85}\u{feff}"})];
        assert_eq!(
            build_slice_summary(&entries),
            format!("{CHECKPOINT_MARKER}\n\nEarlier checkpoint:\nkept\u{85}")
        );
        assert_eq!(
            build_slice_summary(&[
                json!({"type":"compaction","id":"c","summary":"\u{feff}\u{2028}"})
            ]),
            CHECKPOINT_MARKER
        );
    }

    #[test]
    fn the_plan_measures_the_pinned_first_user_message_the_append_projects() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        // Spaced text: an unbroken run of 512+ base64 characters counts four times over (weightedChars).
        // The brief (1000 tokens) and the dropped reply (3000) leave a 3000-token window only by
        // cutting at the second user turn (1600), so the slice must pin the brief it drops.
        let first = manager
            .append_message(json!({"role": "user", "content": "x ".repeat(2_000), "timestamp": 1}));
        manager.append_message(
            json!({"role": "assistant", "content": [{"type": "text", "text": "y".repeat(12_000)}],
            "provider": "p", "model": "m", "timestamp": 2}),
        );
        manager
            .append_message(json!({"role": "user", "content": "z ".repeat(3_200), "timestamp": 3}));
        manager.append_message(
            json!({"role": "assistant", "content": [{"type": "text", "text": "done"}],
            "provider": "p", "model": "m", "timestamp": 4}),
        );
        let entries = manager.entries();
        let projection = projection_for(3_000.0, 5_700.0);
        let plan = plan_resume_slice(&entries, &projection, 1.0).expect("a slice fits");
        assert_ne!(plan.first_kept_entry_id, first["id"].as_str().expect("id"));
        // The appended slice pins the first user message; the plan's estimate is that context's.
        let entry = manager.append_compaction(
            &plan.summary,
            &plan.first_kept_entry_id,
            plan.tokens_before as i64,
            None,
            None,
            Some(false),
        );
        assert!(entry.get("firstUserMessage").is_some());
        let appended = manager
            .current_context()
            .messages
            .iter()
            .map(estimate_tokens)
            .sum::<u64>() as f64;
        assert_eq!(plan.tokens_after, appended);
        // Brief (1000) + kept turn (1600 + 1) + summary: the estimate charges the pin.
        assert!(plan.tokens_after >= 2_601.0);
    }

    #[test]
    fn long_carried_summary_is_cut_to_8000_utf16_units() {
        let entries = [json!({"type":"compaction","id":"c","summary":"\u{1f600}".repeat(5000)})];
        let summary = build_slice_summary(&entries);
        let bounded = summary
            .split_once("Earlier checkpoint:\n")
            .expect("carried")
            .1;
        assert_eq!(bounded.encode_utf16().count(), 8000);
        assert!(bounded.ends_with("\u{fffd}\n[Earlier checkpoint truncated]"));
    }

    #[test]
    fn an_oversized_oldest_turn_is_dropped_at_the_earliest_user_turn_that_fits() {
        // The pinned brief (1000 tokens) and the oldest turn (2400) overflow a 3000-token window
        // together, and `find_cut_point` keeps the turn that crosses its budget, so halving never
        // drops that turn: only a cut at a later user turn fits.
        let entries = recorded(&[
            user(&tokens(1_000)),
            user(&tokens(2_400)),
            reply("ok", "stop"),
            user(&tokens(50)),
            reply("ok", "stop"),
            user(&tokens(50)),
            reply("done", "stop"),
        ]);
        let plan = plan_resume_slice(&entries, &projection_for(3_000.0, 3_503.0), 1.0)
            .expect("a later user turn fits beside the brief");
        // The earliest fitting turn, not the last: the second small turn fits as well.
        assert_eq!(
            plan.first_kept_entry_id,
            entries[3]["id"].as_str().expect("id")
        );
        assert_eq!(plan.dropped_entries, 3);
        assert!(
            plan.tokens_after > 1_000.0,
            "the estimate charges the pinned brief"
        );
        assert!(plan.tokens_after <= 3_000.0);
    }

    #[test]
    fn no_plan_when_no_user_turn_fits_beside_the_pinned_brief() {
        // Each later turn fits the window alone (2400 tokens) but not beside the 1000-token brief.
        let entries = recorded(&[
            user(&tokens(1_000)),
            user(&tokens(2_400)),
            reply("ok", "stop"),
            user(&tokens(2_400)),
            reply("done", "stop"),
        ]);
        assert_eq!(
            plan_resume_slice(&entries, &projection_for(3_000.0, 5_802.0), 1.0),
            None
        );
    }

    #[test]
    fn the_token_scale_charges_the_estimate_and_moves_the_cut() {
        // About 1,500 estimated tokens fit a 3,000-token window whole, so an unscaled plan keeps
        // every entry. At 2 reported tokens per estimated token the same transcript charges about
        // 3,000 and must be cut (senpi#3447).
        let entries = recorded(&[
            user(&tokens(500)),
            reply("ok", "stop"),
            user(&tokens(500)),
            reply("ok", "stop"),
            user(&tokens(500)),
            reply("done", "stop"),
        ]);
        let projection = projection_for(3_000.0, 3_100.0);

        let unscaled = plan_resume_slice(&entries, &projection, 1.0).expect("an unscaled plan");
        assert_eq!(
            unscaled.first_kept_entry_id,
            entries[0]["id"].as_str().expect("id")
        );
        assert_eq!(unscaled.dropped_entries, 0);

        let scaled = plan_resume_slice(&entries, &projection, 2.0).expect("a scaled plan");
        assert_ne!(scaled.first_kept_entry_id, unscaled.first_kept_entry_id);
        assert!(scaled.dropped_entries > 0);
        assert!(scaled.tokens_after <= 3_000.0);
    }

    #[test]
    fn the_earliest_turn_fallback_keeps_a_completed_reply() {
        // The last user turn is the request that just failed. A cut there fits but keeps nothing
        // else, which repairs nothing, so the slice is refused (#1873).
        for failed in ["error", "aborted"] {
            let entries = recorded(&[
                user(&tokens(1_000)),
                user(&tokens(2_400)),
                reply("ok", "stop"),
                user(&tokens(50)),
                reply("", failed),
            ]);
            assert_eq!(
                plan_resume_slice(&entries, &projection_for(3_000.0, 3_451.0), 1.0),
                None,
                "a {failed} reply is no completed reply"
            );
        }
    }
}
