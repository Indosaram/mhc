//! Session wiring of the claim-receipt check (`ReceiptCheckExtension`).

use super::classify::classify_claims;
use super::evidence::build_timeline;
use super::matching::{Verdict, evaluate_claims};
use crate::switches::{any_flag_on, component_disabled};
use crate::turn_outcome::{TurnPayload, assistant_text, check_turn_outcome};
use maho_ai::types::ContentBlock;
use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionContext, ExtensionEvent,
    ExtensionHandler, FlagType, InputSource, SessionCompactEvent, SessionEntry,
};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

pub const VERDICT_TYPE: &str = "omo-claim-receipt:verdict";
pub const NUDGE_TYPE: &str = "omo-claim-receipt:nudge";
pub const NUDGE_FLAG: &str = "claim-receipt-nudge";
pub const LEGACY_NUDGE_FLAG: &str = "omo-senpi-claim-receipt-nudge";
pub const DISABLE_FLAG: &str = "claim-receipt-disabled";
pub const LEGACY_DISABLE_FLAG: &str = "omo-senpi-claim-receipt-disabled";
/// Flagged verdicts kept per user message.
pub const FLAGGED_KEEP: usize = 20;

const SENTENCE_LIMIT: usize = 160;
const SENTENCE_KEEP: usize = 157;
const GATE_OPEN: &str = "<claim-receipt-flags>";
const GATE_CLOSE: &str = "</claim-receipt-flags>";
const MEMORY_LANE_ENVS: [&str; 2] = ["SENPI_MEMORY_REFLECTION", "SENPI_MEMORY_FACTS"];
const MEMORY_LANE_MARKER: &str = "MHC_MEMORY_LANE";

#[derive(Default)]
struct SessionState {
    epoch: u64,
    flagged: VecDeque<Verdict>,
    nudged_epoch: Option<u64>,
    turn: Option<TurnPayload>,
}

#[derive(Clone, Default)]
pub struct ReceiptCheckExtension {
    sessions: Arc<Mutex<HashMap<String, SessionState>>>,
}

fn cut_sentence(sentence: &str) -> String {
    if sentence.chars().count() > SENTENCE_LIMIT {
        let kept: String = sentence.chars().take(SENTENCE_KEEP).collect();
        format!("{kept}...")
    } else {
        sentence.to_owned()
    }
}

fn verdict_line(verdict: &Verdict) -> String {
    let quoted = serde_json::to_string(&cut_sentence(&verdict.claim.sentence))
        .unwrap_or_else(|_| String::from("\"\""));
    let mut line = format!(
        "- {quoted}: {}",
        verdict
            .reason
            .map_or("not backed by a check", |reason| reason.explanation())
    );
    if let Some(check) = &verdict.receipt {
        line.push_str(&format!(
            "; latest check: entry {} ({}, {})",
            check.entry_id,
            check.kind.as_str(),
            check.outcome.as_str()
        ));
    }
    if let Some(edit) = &verdict.invalidated_by {
        line.push_str(&format!(
            "; edited afterwards in entry {} ({})",
            edit.entry_id,
            edit.paths.join(", ")
        ));
    }
    line
}

/// The visible notice for flagged verdicts.
pub fn nudge_text(flagged: &[&Verdict]) -> String {
    let lines: Vec<String> = flagged
        .iter()
        .map(|verdict| verdict_line(verdict))
        .collect();
    format!(
        "<claim-receipt>\nSome statements in your last answer have no check in this session behind them:\n{}\nFor each one, either run the check and report what it printed, or say plainly that it is unverified. This is advice; it appears at most once per user message.\n</claim-receipt>",
        lines.join("\n")
    )
}

/// The block appended to a gate reviewer's assignment.
pub fn gate_block(flagged: &[Verdict]) -> String {
    let lines: Vec<String> = flagged.iter().map(verdict_line).collect();
    format!(
        "{GATE_OPEN}\nThe delegating session made these claims without a check behind them. Do not take any of them on trust; verify each one yourself:\n{}\n{GATE_CLOSE}",
        lines.join("\n")
    )
}

fn ends_with_gate_reviewer(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    name == "gate-reviewer" || name.ends_with("-gate-reviewer")
}

/// True when a `task` item is a gate review: its agent/name ends in `gate-reviewer`, or its
/// assignment opens as a final verification review or mentions a gate review.
pub fn is_gate_review_task(agent: Option<&str>, name: Option<&str>, prompt: &str) -> bool {
    if agent.is_some_and(ends_with_gate_reviewer) || name.is_some_and(ends_with_gate_reviewer) {
        return true;
    }
    let lower = prompt.trim_start().to_ascii_lowercase();
    lower.starts_with("task: act as a rigorous final verification reviewer")
        || lower.contains("gate review")
}

fn prompt_key(item: &Value) -> &'static str {
    if item.get("task").is_some_and(Value::is_string) || item.get("prompt").is_none() {
        "task"
    } else {
        "prompt"
    }
}

fn append_to_item(item: &mut Value, inherited_agent: Option<&str>, block: &str) -> bool {
    let agent = item
        .get("agent")
        .or_else(|| item.get("subagent_type"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| inherited_agent.map(str::to_owned));
    let name = item.get("name").and_then(Value::as_str).map(str::to_owned);
    let key = prompt_key(item);
    let Some(prompt) = item.get(key).and_then(Value::as_str) else {
        return false;
    };
    if !is_gate_review_task(agent.as_deref(), name.as_deref(), prompt) || prompt.contains(GATE_OPEN)
    {
        return false;
    }
    let updated = format!("{prompt}\n\n{block}");
    item[key] = Value::String(updated);
    true
}

/// Appends `block` to the gate-reviewer items of a `task` call input; true when anything changed.
pub fn add_gate_block(input: &mut Value, block: &str) -> bool {
    let top_agent = input
        .get("agent")
        .or_else(|| input.get("subagent_type"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut changed = append_to_item(input, None, block);
    if let Some(items) = input.get_mut("tasks").and_then(Value::as_array_mut) {
        for item in items {
            changed |= append_to_item(item, top_agent.as_deref(), block);
        }
    }
    changed
}

/// The persisted verdict record.
pub fn verdict_record(
    answer_entry_id: &str,
    epoch: u64,
    nudged: bool,
    verdicts: &[Verdict],
) -> Value {
    json!({
        "version": 1,
        "answerEntryId": answer_entry_id,
        "epoch": epoch,
        "flagged": verdicts.iter().any(Verdict::flagged),
        "nudged": nudged,
        "verdicts": verdicts.iter().map(Verdict::to_json).collect::<Vec<_>>(),
    })
}

fn memory_lane_child() -> bool {
    MEMORY_LANE_ENVS
        .iter()
        .any(|name| std::env::var(name).is_ok_and(|value| value == "1"))
        || std::env::var(MEMORY_LANE_MARKER).is_ok_and(|value| !value.is_empty())
}

fn session_of(ctx: &ExtensionContext) -> String {
    ctx.session_manager.session_id().to_owned()
}

impl ReceiptCheckExtension {
    fn with_state<R>(&self, session: &str, apply: impl FnOnce(&mut SessionState) -> R) -> R {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        apply(sessions.entry(session.to_owned()).or_default())
    }

    /// Stores the finished turn of `session` (from `agent_end`).
    pub fn record_turn(&self, session: &str, turn: TurnPayload) {
        self.with_state(session, |state| state.turn = Some(turn));
    }

    /// A user message starts a new epoch: flags are cleared and a nudge is allowed again.
    pub fn on_user_input(&self, session: &str) {
        self.with_state(session, |state| {
            state.epoch += 1;
            state.flagged.clear();
            state.nudged_epoch = None;
        });
    }

    /// Evaluates the recorded turn of `session` against the session branch and returns the
    /// boundary entries to append (the verdict record, then the nudge when one is due). `branch` is
    /// called only when the answer makes a claim to check.
    pub fn on_settle(
        &self,
        session: &str,
        branch: impl FnOnce() -> Vec<SessionEntry>,
        context: &Value,
        nudge_enabled: bool,
    ) -> Vec<Value> {
        let mut entries = Vec::new();
        let outcome = context.get("outcome").and_then(Value::as_str);
        if outcome.is_some_and(|outcome| outcome != "completed") || memory_lane_child() {
            return entries;
        }
        let Some(turn) = self.with_state(session, |state| state.turn.take()) else {
            return entries;
        };
        if check_turn_outcome(&turn).is_err() {
            return entries;
        }
        let Some(answer) = turn.last_assistant() else {
            return entries;
        };
        if answer
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolCall(_)))
        {
            return entries;
        }
        let claims = classify_claims(&assistant_text(answer));
        if claims.is_empty() {
            return entries;
        }
        let branch = branch();
        let answer_index = branch.iter().rposition(|entry| {
            entry.kind == "message"
                && entry
                    .data
                    .get("message")
                    .and_then(|message| message.get("role"))
                    .and_then(Value::as_str)
                    == Some("assistant")
        });
        let answer_entry_id = answer_index
            .map(|index| branch[index].id.clone())
            .unwrap_or_default();
        let timeline = build_timeline(&branch, answer_index.unwrap_or(branch.len()));
        let verdicts = evaluate_claims(&claims, &timeline);
        let flagged: Vec<&Verdict> = verdicts
            .iter()
            .filter(|verdict| verdict.flagged())
            .collect();
        let (epoch, nudge) = self.with_state(session, |state| {
            for verdict in &flagged {
                state.flagged.push_back((*verdict).clone());
            }
            while state.flagged.len() > FLAGGED_KEEP {
                state.flagged.pop_front();
            }
            let nudge =
                nudge_enabled && !flagged.is_empty() && state.nudged_epoch != Some(state.epoch);
            if nudge {
                state.nudged_epoch = Some(state.epoch);
            }
            (state.epoch, nudge)
        });
        entries.push(json!({
            "type": "custom",
            "customType": VERDICT_TYPE,
            "data": verdict_record(&answer_entry_id, epoch, nudge, &verdicts),
        }));
        if nudge {
            entries.push(json!({
                "type": "custom_message",
                "customType": NUDGE_TYPE,
                "content": nudge_text(&flagged),
                "display": true,
                "details": {
                    "answerEntryId": answer_entry_id,
                    "flagged": flagged.iter().map(|verdict| verdict.to_json()).collect::<Vec<_>>(),
                },
            }));
        }
        entries
    }

    /// Flagged verdicts of the current user message for `session`.
    pub fn flagged(&self, session: &str) -> Vec<Verdict> {
        self.with_state(session, |state| state.flagged.iter().cloned().collect())
    }
}

impl Extension for ReceiptCheckExtension {
    fn register(&self, api: &mut ExtensionApi) {
        api.register_flag(
            NUDGE_FLAG,
            FlagType::Boolean {
                default: Some(false),
            },
            Some(
                "Show a notice when an answer claims results no check in the session backs".into(),
            ),
        );
        api.register_flag_hidden(
            LEGACY_NUDGE_FLAG,
            FlagType::Boolean {
                default: Some(false),
            },
            None,
        );
        api.register_flag(
            DISABLE_FLAG,
            FlagType::Boolean {
                default: Some(false),
            },
            Some("Turn the claim-receipt check off".into()),
        );
        let runtime = api.runtime.clone();
        let off =
            Arc::new(move || component_disabled(&runtime, &[DISABLE_FLAG, LEGACY_DISABLE_FLAG]));
        if off() {
            return;
        }
        let runtime = api.runtime.clone();
        let nudge_on = Arc::new(move || any_flag_on(&runtime, &[NUDGE_FLAG, LEGACY_NUDGE_FLAG]));

        let this = self.clone();
        let disabled = Arc::clone(&off);
        let on_input: ExtensionHandler = Arc::new(move |event, ctx| {
            let (this, disabled) = (this.clone(), Arc::clone(&disabled));
            Box::pin(async move {
                if let ExtensionEvent::Input(input) = event
                    && input.source != InputSource::Extension
                    && !disabled()
                {
                    this.on_user_input(&session_of(ctx));
                }
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::Input, on_input);

        let this = self.clone();
        let on_end: ExtensionHandler = Arc::new(move |event, ctx| {
            let this = this.clone();
            Box::pin(async move {
                if let ExtensionEvent::AgentEnd {
                    messages,
                    aborted,
                    will_retry,
                    ..
                } = event
                {
                    let payload = TurnPayload::from_agent_end(messages, *aborted, *will_retry);
                    this.record_turn(&session_of(ctx), payload);
                }
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::AgentEnd, on_end);

        let this = self.clone();
        let (disabled, nudge) = (Arc::clone(&off), Arc::clone(&nudge_on));
        let on_settle: ExtensionHandler = Arc::new(move |event, ctx| {
            let (this, disabled, nudge) = (this.clone(), Arc::clone(&disabled), Arc::clone(&nudge));
            Box::pin(async move {
                if let ExtensionEvent::AgentBeforeSettle {
                    entries, context, ..
                } = event
                    && !disabled()
                {
                    // PERF-DIVERGENCE(omo claim-receipt): the branch copy is taken only when the
                    // answer makes a claim; the verdicts are identical.
                    let added = this.on_settle(
                        &session_of(ctx),
                        || ctx.session_manager.get_branch(),
                        context,
                        nudge(),
                    );
                    entries.extend(added);
                }
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::AgentBeforeSettle, on_settle);

        let this = self.clone();
        let (disabled, nudge) = (Arc::clone(&off), Arc::clone(&nudge_on));
        let on_tool_call: ExtensionHandler = Arc::new(move |event, ctx| {
            let (this, disabled, nudge) = (this.clone(), Arc::clone(&disabled), Arc::clone(&nudge));
            Box::pin(async move {
                if let ExtensionEvent::ToolCall(call) = event
                    && call.tool_name == "task"
                    && !disabled()
                    && nudge()
                {
                    let flagged = this.flagged(&session_of(ctx));
                    if !flagged.is_empty() {
                        add_gate_block(&mut call.input, &gate_block(&flagged));
                    }
                }
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::ToolCall, on_tool_call);

        let this = self.clone();
        let on_compact: ExtensionHandler = Arc::new(move |event, ctx| {
            let this = this.clone();
            Box::pin(async move {
                if matches!(
                    event,
                    ExtensionEvent::SessionCompact(SessionCompactEvent::Accepted { .. })
                ) {
                    this.with_state(&session_of(ctx), |state| state.nudged_epoch = None);
                }
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::SessionCompact, on_compact);

        let this = self.clone();
        let on_shutdown: ExtensionHandler = Arc::new(move |_event, ctx| {
            let this = this.clone();
            Box::pin(async move {
                this.sessions
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&session_of(ctx));
                Ok(EventResult::None)
            })
        });
        api.on(EventKind::SessionShutdown, on_shutdown);
    }
}
