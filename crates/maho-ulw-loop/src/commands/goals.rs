//! `add-goal` and `record-review-blockers`: the commands that append stories to a plan.

use super::{Ctx, Reply, goal_not_found, status_text};
use crate::args::Args;
use crate::driver;
use crate::error::{UlwError, UlwResult};
use crate::handoff;
use crate::model::{LedgerEntry, now_rfc3339, to_json};
use crate::rules;
use crate::store;
use serde_json::json;

pub fn add_goal(ctx: &Ctx, args: &Args) -> UlwResult<Reply> {
    let title = args
        .required("title")
        .ok_or_else(|| UlwError::missing("--title"))?;
    let objective = args
        .required("objective")
        .ok_or_else(|| UlwError::missing("--objective"))?;

    let mutation = store::mutate(&ctx.paths, ctx.lock_wait, |plan, _ledger| {
        let now = now_rfc3339();
        let mut index = plan.goals.len() + 1;
        let id = loop {
            let candidate = rules::story_id(index, &title);
            if plan.story(&candidate).is_none() {
                break candidate;
            }
            index += 1;
        };
        plan.goals.push(rules::new_story(
            id.clone(),
            title.clone(),
            objective.clone(),
            &now,
        ));
        plan.updated_at = now.clone();
        let entry = LedgerEntry::new("goal_added", &now)
            .goal(&id)
            .message(title.clone());
        Ok((id, vec![entry]))
    })?;

    let id = mutation.value;
    let plan = mutation.plan;
    let story = plan
        .story(&id)
        .ok_or_else(|| goal_not_found("ULW_LOOP_GOAL_NOT_FOUND", &id))?;
    let json = json!({
        "ok": true,
        "plan": to_json(&plan)?,
        "goal": to_json(story)?,
        "summary": rules::summary(&plan),
    });
    let text = format!("ulw-loop: added {id}\n{}", status_text(&plan));
    Ok(Reply::ok(json, text))
}

pub fn record_review_blockers(ctx: &Ctx, args: &Args) -> UlwResult<Reply> {
    let goal_id = args
        .required("goal-id")
        .ok_or_else(|| UlwError::missing("--goal-id"))?;
    let title = args
        .required("title")
        .ok_or_else(|| UlwError::missing("--title"))?;
    let objective = args
        .required("objective")
        .ok_or_else(|| UlwError::missing("--objective"))?;
    let evidence = args
        .required("evidence")
        .ok_or_else(|| UlwError::missing("--evidence"))?;
    let snapshot_arg = args
        .required("codex-goal-json")
        .ok_or_else(|| UlwError::missing("--codex-goal-json"))?;
    let snapshot = driver::parse_snapshot_arg(&snapshot_arg, &ctx.paths.repo_root)?;
    let sid = &ctx.paths.sid;

    let mutation = store::mutate(&ctx.paths, ctx.lock_wait, |plan, _ledger| {
        let now = now_rfc3339();
        let story = plan
            .story(&goal_id)
            .ok_or_else(|| goal_not_found("ulw_loop_goal_not_found", &goal_id))?;
        if story.status != "in_progress" {
            return Err(UlwError::new(
                "ulw_loop_goal_not_in_progress",
                format!(
                    "story {goal_id} is {}; review blockers can only be recorded for the story in progress",
                    story.status
                ),
            )
            .with_details(json!({ "goalId": goal_id, "status": story.status })));
        }
        if !rules::is_final_candidate(plan, &goal_id) {
            return Err(UlwError::new(
                "ulw_loop_not_final_story",
                format!(
                    "story {goal_id} is not the final story, so it has no final review to block"
                ),
            )
            .with_details(json!({ "goalId": goal_id })));
        }
        let expected = rules::expected_objective(plan, Some(story));
        let accepted = rules::accepted_objectives(plan, Some(story));
        let reconciliation = driver::reconcile(plan, &expected, &accepted, Some(&snapshot), false);

        let new_id = rules::next_plain_id(plan, 1);
        let blocked = plan
            .story_mut(&goal_id)
            .ok_or_else(|| goal_not_found("ulw_loop_goal_not_found", &goal_id))?;
        blocked.status = "review_blocked".to_owned();
        blocked.review_blocked_at = Some(now.clone());
        blocked.evidence = Some(evidence.clone());
        blocked.clear_blocker_fields();
        blocked.superseded_by = vec![new_id.clone()];
        blocked.updated_at = now.clone();
        if plan.active_goal_id.as_deref() == Some(goal_id.as_str()) {
            plan.active_goal_id = None;
        }
        let mut added = rules::new_story(new_id.clone(), title.clone(), objective.clone(), &now);
        added.supersedes = vec![goal_id.clone()];
        plan.goals.push(added);
        plan.updated_at = now.clone();

        let mut review_entry = LedgerEntry::new("goal_review_blocked", &now)
            .goal(&goal_id)
            .status("review_blocked");
        review_entry.evidence = Some(json!(evidence));
        review_entry.codex_goal = Some(snapshot.raw.clone());
        let added_entry = LedgerEntry::new("goal_added", &now)
            .goal(&new_id)
            .message(title.clone());
        let blocker_entry = LedgerEntry::new("blocker_recorded", &now)
            .goal(&goal_id)
            .message(format!("blocked by new story {new_id}"));
        let mut next_actions = reconciliation.next_actions;
        next_actions.push(format!(
            "Start the blocker story {new_id} with `{}`.",
            handoff::command(sid, "complete-goals", "--json")
        ));
        Ok((
            (new_id, reconciliation.warnings, next_actions),
            vec![review_entry, added_entry, blocker_entry],
        ))
    })?;

    let (new_id, warnings, next_actions) = mutation.value;
    let plan = mutation.plan;
    let blocked = plan
        .story(&goal_id)
        .ok_or_else(|| goal_not_found("ulw_loop_goal_not_found", &goal_id))?;
    let added = plan
        .story(&new_id)
        .ok_or_else(|| goal_not_found("ulw_loop_goal_not_found", &new_id))?;
    let json = json!({
        "ok": true,
        "plan": to_json(&plan)?,
        "blockedGoal": to_json(blocked)?,
        "goal": to_json(added)?,
        "ledgerEntries": to_json(&mutation.entries)?,
        "nextActions": next_actions,
        "warnings": warnings,
        "summary": rules::summary(&plan),
    });
    let text =
        format!("ulw-loop: {goal_id} -> review_blocked; added {new_id} (pending) to supersede it");
    Ok(Reply::ok(json, text))
}
