//! `complete-goals`: resumes the story in progress or starts the next schedulable one.

use super::{Ctx, Reply, goal_not_found};
use crate::args::Args;
use crate::error::UlwResult;
use crate::handoff;
use crate::model::{LedgerEntry, Plan, now_rfc3339, to_json};
use crate::rules;
use crate::store;
use serde_json::{Map, Value, json};

/// What the start logic decided for the plan.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Step {
    Done,
    Resume(String),
    Start(String),
}

/// Picks what to work on next. Only `Start` changes the plan and returns ledger entries.
pub(super) fn next_step(
    plan: &mut Plan,
    retry_failed: bool,
    now: &str,
) -> (Step, Vec<LedgerEntry>) {
    if rules::is_done(plan) {
        return (Step::Done, Vec::new());
    }
    if let Some(story) = plan
        .goals
        .iter()
        .find(|story| story.status == "in_progress" && rules::is_schedulable(story))
    {
        return (Step::Resume(story.id.clone()), Vec::new());
    }
    let mut entries = Vec::new();
    let pending = plan
        .goals
        .iter()
        .position(|story| story.status == "pending" && rules::is_schedulable(story));
    let index = match pending {
        Some(index) => index,
        None if retry_failed => {
            let failed = plan.goals.iter().position(|story| {
                story.status == "failed" && rules::is_schedulable(story) && !story.non_retriable
            });
            let Some(index) = failed else {
                return (Step::Done, Vec::new());
            };
            let retried = &plan.goals[index];
            entries.push(
                LedgerEntry::new("goal_retried", now)
                    .goal(&retried.id)
                    .status("pending")
                    .message(retried.failure_reason.clone().unwrap_or_default()),
            );
            index
        }
        None => return (Step::Done, Vec::new()),
    };
    let story = &mut plan.goals[index];
    story.status = "in_progress".to_owned();
    story.attempt += 1;
    story.started_at = Some(now.to_owned());
    story.updated_at = now.to_owned();
    story.clear_blocker_fields();
    let id = story.id.clone();
    let attempt = story.attempt;
    plan.active_goal_id = Some(id.clone());
    plan.updated_at = now.to_owned();
    entries.push(
        LedgerEntry::new("goal_started", now)
            .goal(&id)
            .status("in_progress")
            .message(format!("Attempt {attempt}")),
    );
    (Step::Start(id), entries)
}

/// The JSON fields and the plain text that describe a step: the story and its instruction, or
/// the reason nothing is left to start.
pub(super) fn describe(
    plan: &Plan,
    step: &Step,
    sid: &str,
) -> UlwResult<(Map<String, Value>, String)> {
    let mut fields = Map::new();
    match step {
        Step::Resume(id) | Step::Start(id) => {
            let story = plan
                .story(id)
                .ok_or_else(|| goal_not_found("ulw_loop_goal_not_found", id))?;
            let instruction = handoff::instruction(plan, story, sid);
            fields.insert("resumed".to_owned(), json!(matches!(step, Step::Resume(_))));
            fields.insert("goal".to_owned(), to_json(story)?);
            fields.insert("instruction".to_owned(), instruction.to_json());
            Ok((fields, instruction.text))
        }
        Step::Done => {
            let blocked = plan
                .goals
                .iter()
                .find(|story| story.status == "needs_user_decision" && story.non_retriable);
            let note = blocked.map(handoff::handoff);
            let text = note.clone().unwrap_or_else(|| handoff::done_line(plan));
            fields.insert("done".to_owned(), json!(true));
            fields.insert("blocked".to_owned(), json!(blocked.is_some()));
            fields.insert("handoff".to_owned(), json!(note));
            Ok((fields, text))
        }
    }
}

pub fn run(ctx: &Ctx, args: &Args) -> UlwResult<Reply> {
    let retry = args.flag("retry-failed");
    let sid = &ctx.paths.sid;
    let now = now_rfc3339();
    let state = store::require(&ctx.paths)?;
    let (probe, _) = next_step(&mut state.plan.clone(), retry, &now);
    let (plan, step) = if matches!(probe, Step::Start(_)) {
        let mutation = store::mutate(&ctx.paths, ctx.lock_wait, |plan, _ledger| {
            Ok(next_step(plan, retry, &now))
        })?;
        (mutation.plan, mutation.value)
    } else {
        (state.plan, probe)
    };
    let (fields, text) = describe(&plan, &step, sid)?;
    let mut doc = Map::new();
    doc.insert("ok".to_owned(), Value::Bool(true));
    doc.extend(fields);
    if step == Step::Done {
        doc.insert("summary".to_owned(), rules::summary(&plan));
    }
    doc.insert("plan".to_owned(), to_json(&plan)?);
    Ok(Reply::ok(Value::Object(doc), text))
}
