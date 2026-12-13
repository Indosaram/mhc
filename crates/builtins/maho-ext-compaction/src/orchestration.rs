use crate::{
    idle::{IdleCompactionDecision, should_warm_at_idle},
    policy::{self, CompactionYield},
    speculation_lead::*,
    tool_admission::*,
};
use maho_core::compaction::{compaction::estimate_tokens, settings::CompactionSettings};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompactionGeometry {
    pub reserve_tokens: f64,
    pub threshold_tokens: f64,
    pub lead_tokens: f64,
}
pub fn resolve_compaction_geometry(
    context_window: f64,
    settings: &CompactionSettings,
    last_yield: Option<CompactionYield>,
) -> CompactionGeometry {
    let threshold_tokens =
        context_window * policy::compute_effective_threshold(context_window, last_yield);
    CompactionGeometry {
        reserve_tokens: policy::resolve_effective_reserve_tokens(
            context_window,
            settings.reserve_tokens as f64,
            settings.ideal.reserve_scaling_enabled,
        ),
        threshold_tokens,
        lead_tokens: resolve_speculation_lead_tokens(
            threshold_tokens,
            settings.ideal.speculative_lead_tokens,
        ),
    }
}
pub fn should_defer_grace_band(
    tokens: f64,
    geometry: CompactionGeometry,
    context_window: f64,
    in_flight: bool,
    enabled: Option<bool>,
) -> bool {
    in_flight
        && enabled != Some(false)
        && is_within_grace_band(
            tokens,
            geometry.threshold_tokens,
            geometry.lead_tokens,
            context_window,
            geometry.reserve_tokens,
        )
}
pub fn inject_token_budget_reminder(messages: &[Value], reminder: Option<&str>) -> Vec<Value> {
    let Some(reminder) = reminder.filter(|r| !r.is_empty()) else {
        return messages.to_vec();
    };
    let mut output = messages.to_vec();
    if let Some(message) = output
        .iter_mut()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
    {
        let content = match message.get("content") {
            Some(Value::String(s)) => vec![json!({"type":"text","text":s})],
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        if content.first().is_some_and(|b| {
            b.get("type").and_then(Value::as_str) == Some("text")
                && b.get("text").and_then(Value::as_str) == Some(reminder)
        }) {
            return output;
        }
        message["content"] = Value::Array(
            std::iter::once(json!({"type":"text","text":reminder}))
                .chain(content)
                .collect(),
        );
    }
    output
}
/// The token-budget reminder never touches the system prompt (cache prefix): it always rides a message placed
/// before the prompt, a hidden `compaction-token-budget` custom message when there is no other one, tagged with
/// `details.tokenBudgetReminderEpoch` so a reload inside the same epoch does not deliver it again.
pub fn resolve_before_agent_start_message(
    message: Option<&Value>,
    reminder: Option<&str>,
    enabled: Option<bool>,
    reminder_epoch: Option<&str>,
) -> Option<Value> {
    let Some(reminder) = reminder
        .filter(|r| !r.is_empty())
        .filter(|_| enabled != Some(false))
    else {
        return message.cloned();
    };
    let mut output = message
        .cloned()
        .unwrap_or_else(|| json!({"customType":"compaction-token-budget","display":false}));
    output["content"] = json!(match message {
        Some(message) => format!(
            "{}\n\n{reminder}",
            message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
        ),
        None => reminder.to_owned(),
    });
    output["placement"] = json!("before-prompt");
    let mut details = message
        .and_then(|message| message.get("details"))
        .filter(|details| details.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    if let Some(epoch) = reminder_epoch {
        details["tokenBudgetReminderEpoch"] = json!(epoch);
    }
    output["details"] = details;
    Some(output)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleWarmAction {
    None,
    Start,
    Replace,
}
pub fn resolve_idle_warm_action(
    decision: &IdleCompactionDecision<'_>,
    armed_at_tokens: Option<f64>,
) -> IdleWarmAction {
    if !should_warm_at_idle(decision) {
        return IdleWarmAction::None;
    }
    match armed_at_tokens {
        None => IdleWarmAction::Start,
        Some(armed)
            if is_warm_result_stale(
                armed,
                decision.tokens.unwrap_or(0.0),
                decision.settings.keep_recent_tokens as f64,
            ) =>
        {
            IdleWarmAction::Replace
        }
        Some(_) => IdleWarmAction::None,
    }
}
/// senpi `admitContextToolResult`: one text result under the context window's admission cap.
pub fn admit_context_tool_result(text: &str, context_window: u64) -> (String, bool) {
    let result = admit_tool_result(text, context_window);
    (result.text, result.projected)
}
pub fn admit_context_tool_results(messages: &[Value], window: u64, enabled: bool) -> Vec<Value> {
    admit_owned_context_tool_results(messages.to_vec(), window, enabled)
}
/// [`admit_context_tool_results`] over an owned history, so the disabled path returns it uncopied.
pub(crate) fn admit_owned_context_tool_results(
    output: Vec<Value>,
    window: u64,
    enabled: bool,
) -> Vec<Value> {
    admit_owned_context_tool_results_tracked(output, window, enabled).0
}
/// [`admit_owned_context_tool_results`] plus the ascending indices of the tool results it
/// rewrote. Admission only ever rewrites a tool result's `content`.
pub(crate) fn admit_owned_context_tool_results_tracked(
    mut output: Vec<Value>,
    window: u64,
    enabled: bool,
) -> (Vec<Value>, Vec<usize>) {
    if !enabled {
        return (output, Vec::new());
    }
    let mut changed = Vec::new();
    for (index, message) in output.iter_mut().enumerate() {
        if message.get("role").and_then(Value::as_str) != Some("toolResult") {
            continue;
        }
        if let Some(text) = message.get("content").and_then(Value::as_str) {
            let admitted = admit_tool_result(text, window);
            if admitted.projected {
                message["content"] = json!([{"type":"text","text":admitted.text}]);
                changed.push(index);
            }
            continue;
        }
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let text_tokens: Vec<_> = content
            .iter()
            .map(|part| {
                if part.get("type").and_then(Value::as_str) == Some("text") {
                    estimate_tokens(&json!({"role":"user","content":part["text"],"timestamp":0}))
                } else {
                    0
                }
            })
            .collect();
        let total = text_tokens.iter().sum::<u64>();
        let cap = resolve_tool_result_admission_cap_tokens(window);
        if total <= cap {
            continue;
        }
        let preserved = text_tokens.iter().filter(|&&t| t <= cap).sum::<u64>();
        let preserve_under_cap = preserved <= cap;
        let mut remaining_budget = if preserve_under_cap {
            cap - preserved
        } else {
            cap
        };
        let mut remaining_oversized = if preserve_under_cap {
            text_tokens.iter().filter(|&&t| t > cap).sum::<u64>()
        } else {
            total
        };
        for (part, part_tokens) in content.iter_mut().zip(text_tokens) {
            if part.get("type").and_then(Value::as_str) != Some("text")
                || (preserve_under_cap && part_tokens <= cap)
            {
                continue;
            }
            let budget = remaining_budget * part_tokens / remaining_oversized.max(1);
            let admitted = admit_tool_result_within_budget(
                part.get("text").and_then(Value::as_str).unwrap_or_default(),
                budget,
            );
            remaining_oversized -= part_tokens;
            remaining_budget -= estimate_tokens(&json!({"role":"user","content":admitted.text}));
            if admitted.projected {
                part["text"] = json!(admitted.text);
                if changed.last() != Some(&index) {
                    changed.push(index);
                }
            }
        }
    }
    (output, changed)
}
