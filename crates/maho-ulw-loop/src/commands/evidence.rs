//! `criteria` (a read-only listing) and `record-evidence` (the one command that changes
//! criterion results).

use super::{Ctx, Reply, entry_json, goal_not_found};
use crate::args::Args;
use crate::error::{UlwError, UlwResult};
use crate::model::{LedgerEntry, now_rfc3339, to_json};
use crate::rules;
use crate::store;
use serde_json::json;

pub fn criteria(ctx: &Ctx, args: &Args) -> UlwResult<Reply> {
    let goal_id = args
        .required("goal-id")
        .ok_or_else(|| UlwError::missing("--goal-id"))?;
    let plan = store::require(&ctx.paths)?.plan;
    let story = plan
        .story(&goal_id)
        .ok_or_else(|| goal_not_found("ULW_LOOP_GOAL_NOT_FOUND", &goal_id))?;
    let lines: Vec<String> = story
        .success_criteria
        .iter()
        .map(|criterion| {
            let weight = if criterion.essential == Some(false) {
                "non-essential"
            } else {
                "essential"
            };
            format!(
                "{} [{}] [{weight}] ({}) {} - {}",
                criterion.id,
                criterion.status,
                criterion.user_model,
                criterion.scenario,
                criterion.captured_evidence.as_deref().unwrap_or("pending")
            )
        })
        .collect();
    let text = if lines.is_empty() {
        format!("{goal_id} has no criteria")
    } else {
        lines.join("\n")
    };
    let json = json!({
        "ok": true,
        "goalId": goal_id,
        "criteria": to_json(&story.success_criteria)?,
    });
    Ok(Reply::ok(json, text))
}

pub fn record(ctx: &Ctx, args: &Args) -> UlwResult<Reply> {
    let goal_id = args
        .required("goal-id")
        .ok_or_else(|| UlwError::new("ULW_LOOP_GOAL_ID_REQUIRED", "--goal-id needs a story id"))?;
    let criterion_id = args.required("criterion-id").ok_or_else(|| {
        UlwError::new(
            "ULW_LOOP_CRITERION_ID_REQUIRED",
            "--criterion-id needs a criterion id such as C001",
        )
    })?;
    let status = args.required("status").ok_or_else(|| {
        UlwError::new(
            "ULW_LOOP_EVIDENCE_STATUS_REQUIRED",
            "--status needs one of pass, fail or blocked",
        )
    })?;
    let kind = match status.as_str() {
        "pass" => "evidence_captured",
        "fail" => "criterion_failed",
        "blocked" => "criterion_blocked",
        other => {
            return Err(UlwError::new(
                "ULW_LOOP_EVIDENCE_STATUS_INVALID",
                format!("--status must be pass, fail or blocked, got \"{other}\""),
            )
            .with_details(json!({ "status": other })));
        }
    };
    let evidence = args.required("evidence").ok_or_else(|| {
        UlwError::new(
            "ULW_LOOP_EVIDENCE_REQUIRED",
            "--evidence needs a description of what was observed",
        )
    })?;
    let notes = args.required("notes");

    let mutation = store::mutate(&ctx.paths, ctx.lock_wait, |plan, _ledger| {
        let now = now_rfc3339();
        let story = plan
            .story_mut(&goal_id)
            .ok_or_else(|| goal_not_found("ULW_LOOP_GOAL_NOT_FOUND", &goal_id))?;
        let criterion = story
            .success_criteria
            .iter_mut()
            .find(|criterion| criterion.id == criterion_id)
            .ok_or_else(|| {
                UlwError::new(
                    "ULW_LOOP_CRITERION_NOT_FOUND",
                    format!("story {goal_id} has no criterion \"{criterion_id}\""),
                )
                .with_details(json!({ "goalId": goal_id, "criterionId": criterion_id }))
            })?;
        let previous = std::mem::replace(&mut criterion.status, status.clone());
        criterion.captured_evidence = Some(evidence.clone());
        criterion.captured_at = Some(now.clone());
        if let Some(notes) = &notes {
            criterion.notes = Some(notes.clone());
        }
        criterion.artifacts = None;
        let criterion = criterion.clone();
        story.updated_at = now.clone();
        let goal = story.clone();
        plan.updated_at = now.clone();

        let mut entry = LedgerEntry::new(kind, &now).goal(&goal_id);
        entry.criterion_id = Some(criterion_id.clone());
        entry.criterion_status = Some(status.clone());
        entry.evidence = Some(json!(evidence));
        entry.captured_evidence = Some(json!(evidence));
        entry.before = Some(json!({ "status": previous }));
        entry.after = Some(json!({
            "goalId": goal_id,
            "criterionId": criterion_id,
            "status": status,
            "evidence": evidence,
            "capturedAt": now,
            "prevStatus": previous,
        }));
        Ok(((goal, criterion), vec![entry]))
    })?;

    let (goal, criterion) = mutation.value;
    let json = json!({
        "ok": true,
        "plan": to_json(&mutation.plan)?,
        "goal": to_json(&goal)?,
        "criterion": to_json(&criterion)?,
        "ledgerEntry": entry_json(&mutation.entries, 0)?,
        "summary": rules::summary(&mutation.plan),
    });
    let text = format!("ulw-loop evidence recorded: {goal_id}/{criterion_id} -> {status}");
    Ok(Reply::ok(json, text))
}
