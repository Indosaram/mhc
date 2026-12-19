use crate::model_usability_budget::ModelUsabilityBudgetProjection;
use maho_core::{
    compaction::compaction::{estimate_tokens, find_cut_point},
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
pub fn plan_resume_slice(
    entries: &[Value],
    projection: &ModelUsabilityBudgetProjection,
) -> Option<ResumeSlicePlan> {
    let overhead = projection.system_prompt_tokens
        + projection.active_tool_schema_tokens
        + projection.output_reserve_tokens
        + projection.compaction_reserve_tokens
        + projection.speculation_lead_tokens
        + projection.safety_margin_tokens;
    let mut target = projection.context_window - overhead;
    if target < 1024.0 {
        return None;
    }
    let previous = latest_compaction(entries);
    let boundary = previous.map_or(0, |(i, e)| {
        entries
            .iter()
            .position(|candidate| candidate.get("id") == e.get("firstKeptEntryId"))
            .unwrap_or(i + 1)
    });
    let summary = build_slice_summary(entries);
    let mut measured = None;
    while target >= 1024.0 {
        let cut = find_cut_point(entries, boundary, entries.len(), target as i64);
        if measured != Some(cut.first_kept_entry_index) {
            measured = Some(cut.first_kept_entry_index);
            if let Some(id) = entries
                .get(cut.first_kept_entry_index)
                .and_then(|e| e.get("id"))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                let mut preview = entries.to_vec();
                let mut entry = json!({"type":"compaction","id":PREVIEW_ENTRY_ID,"parentId":entries.last().and_then(|e|e.get("id")),"timestamp":"1970-01-01T00:00:00.000Z","summary":summary,"firstKeptEntryId":id,"tokensBefore":projection.live_context_tokens,"fromHook":false});
                // The appended slice pins the session's first user message (oh-my-openagent#9570), so its preview counts it.
                // DIVERGENCE(senpi resume-slice.ts): upstream's preview omits the pin; see `pinned_brief_field`.
                if let Some(brief) = maho_core::session_brief::pinned_brief_field(entries, id) {
                    entry["firstUserMessage"] = brief;
                }
                preview.push(entry);
                let after = build_session_context(&preview, Some(PREVIEW_ENTRY_ID))
                    .messages
                    .iter()
                    .map(estimate_tokens)
                    .sum::<u64>() as f64;
                if after + overhead <= projection.context_window {
                    return Some(ResumeSlicePlan {
                        first_kept_entry_id: id.into(),
                        summary,
                        tokens_before: projection.live_context_tokens,
                        tokens_after: after,
                        dropped_entries: cut.first_kept_entry_index.saturating_sub(boundary),
                    });
                }
            }
        }
        target = (target / 2.0).floor();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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
        use maho_core::session_manager::SessionManager;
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
        let projection = ModelUsabilityBudgetProjection {
            model: "m".into(),
            context_window: 3_000.0,
            live_context_tokens: 5_700.0,
            system_prompt_tokens: 0.0,
            active_tool_schema_tokens: 0.0,
            output_reserve_tokens: 0.0,
            compaction_reserve_tokens: 0.0,
            speculation_lead_tokens: 0.0,
            safety_margin_tokens: 0.0,
            safety_margin_profile: "test",
            required_tokens: 5_700.0,
            shortfall_tokens: 2_700.0,
            usable: false,
            admission: crate::model_usability_budget::ModelUsabilityAdmission::Resume,
            verdict: crate::model_usability_budget::ModelUsabilityVerdict::FitsAfterCompaction,
            post_compaction_required_tokens: 0.0,
            compaction_required_tokens: 0.0,
        };
        let plan = plan_resume_slice(&entries, &projection).expect("a slice fits");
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
}
