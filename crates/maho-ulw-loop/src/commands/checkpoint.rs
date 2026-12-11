//! `checkpoint`: records how a story ended (complete, failed or blocked), validates the quality
//! gate that closes the plan, and prints the gate template with `--print-template`.

use super::complete::{Step, describe, next_step};
use super::{Ctx, Reply, entry_json, goal_not_found};
use crate::args::Args;
use crate::batches;
use crate::driver::{self, Snapshot};
use crate::error::{UlwError, UlwResult};
use crate::gate::{self, GateContext, Surface};
use crate::handoff;
use crate::model::{
    AggregateCompletion, LedgerEntry, Plan, Story, ValidationBatch, now_rfc3339, to_json,
};
use crate::rules;
use crate::store;
use serde_json::{Map, Value, json};

struct Input {
    goal_id: String,
    status: String,
    evidence: String,
    snapshot: Option<Snapshot>,
    snapshot_error: Option<UlwError>,
    gate_arg: Option<String>,
    advance: bool,
}

struct Outcome {
    final_aggregate: bool,
    next: Option<Step>,
    warnings: Vec<String>,
    next_actions: Vec<String>,
}

pub fn run(ctx: &Ctx, args: &Args) -> UlwResult<Reply> {
    if args.flag("print-template") {
        return print_template(ctx, args);
    }
    let goal_id = args
        .required("goal-id")
        .ok_or_else(|| UlwError::missing("--goal-id"))?;
    let status = args
        .required("status")
        .ok_or_else(|| UlwError::missing("--status"))?;
    let evidence = args
        .value("evidence")
        .ok_or_else(|| UlwError::missing("--evidence"))?;
    if !matches!(status.as_str(), "complete" | "failed" | "blocked") {
        return Err(UlwError::new(
            "ULW_LOOP_STATUS_INVALID",
            format!("--status must be complete, failed or blocked, got \"{status}\""),
        )
        .with_details(json!({ "status": status })));
    }
    let parsed = args
        .required("codex-goal-json")
        .map(|value| driver::parse_snapshot_arg(&value, &ctx.paths.repo_root));
    let (snapshot, snapshot_error) = match parsed {
        Some(Ok(snapshot)) => (Some(snapshot), None),
        Some(Err(error)) => (None, Some(error)),
        None => (None, None),
    };
    // Only a completing checkpoint reconciles the driver goal, so only there can the snapshot
    // error wait to be reported next to a gate failure.
    let snapshot_error = match (status != "complete", snapshot_error) {
        (true, Some(error)) => return Err(error),
        (_, other) => other,
    };
    let input = Input {
        goal_id,
        status,
        evidence,
        snapshot,
        snapshot_error,
        gate_arg: args.required("quality-gate-json"),
        advance: !args.flag("no-advance"),
    };
    let now = now_rfc3339();
    let mutation = store::mutate(&ctx.paths, ctx.lock_wait, |plan, _ledger| {
        apply(ctx, plan, &input, &now)
    })?;

    let outcome = mutation.value;
    let plan = mutation.plan;
    let sid = &ctx.paths.sid;
    let story = plan
        .story(&input.goal_id)
        .ok_or_else(|| goal_not_found("ulw_loop_goal_not_found", &input.goal_id))?;
    let mut text = format!("ulw-loop checkpoint: {} -> {}", story.id, story.status);
    let mut doc = Map::new();
    doc.insert("ok".to_owned(), Value::Bool(true));
    doc.insert("plan".to_owned(), to_json(&plan)?);
    doc.insert("goal".to_owned(), to_json(story)?);
    doc.insert("ledgerEntry".to_owned(), entry_json(&mutation.entries, 0)?);
    if outcome.final_aggregate {
        doc.insert(
            "aggregateCompletion".to_owned(),
            to_json(&plan.aggregate_completion)?,
        );
    }
    doc.insert("nextActions".to_owned(), json!(outcome.next_actions));
    doc.insert("warnings".to_owned(), json!(outcome.warnings));
    if let Some(step) = &outcome.next {
        let (fields, next_text) = describe(&plan, step, sid)?;
        doc.insert("next".to_owned(), Value::Object(fields));
        text.push('\n');
        text.push_str(&next_text);
    } else {
        for action in &outcome.next_actions {
            text.push_str(&format!("\n- {action}"));
        }
    }
    for warning in &outcome.warnings {
        text.push_str(&format!("\nwarning: {warning}"));
    }
    doc.insert("summary".to_owned(), rules::summary(&plan));
    Ok(Reply::ok(Value::Object(doc), text))
}

fn apply(
    ctx: &Ctx,
    plan: &mut Plan,
    input: &Input,
    now: &str,
) -> UlwResult<(Outcome, Vec<LedgerEntry>)> {
    if plan.story(&input.goal_id).is_none() {
        return Err(goal_not_found("ulw_loop_goal_not_found", &input.goal_id));
    }
    let evidence = input.evidence.trim();
    if evidence.is_empty() {
        return Err(UlwError::new(
            "ulw_loop_evidence_required",
            "checkpoint needs non-empty --evidence describing what was observed",
        ));
    }
    if input.status == "complete" {
        complete(ctx, plan, input, evidence, now)
    } else {
        fail_or_block(plan, input, evidence, now, &ctx.paths.sid)
    }
}

/// Steps 1 and 2 of a completing checkpoint: the batch this story closes is ready, and the
/// criteria gate holds.
fn preconditions(
    plan: &Plan,
    goal_id: &str,
    is_final: bool,
    closing: Option<&ValidationBatch>,
    input: &Input,
) -> UlwResult<()> {
    if let Some(batch) = closing {
        let open = batches::open_members(plan, batch);
        if !open.is_empty() {
            return Err(UlwError::new(
                "ULW_LOOP_VALIDATION_BATCH_OPEN",
                format!(
                    "batch {} still has unresolved members: {}",
                    batch.batch_id,
                    open.join(", ")
                ),
            )
            .with_details(json!({ "batchId": batch.batch_id, "open": open })));
        }
        if input.gate_arg.is_none() {
            return Err(UlwError::new(
                "ULW_LOOP_VALIDATION_BATCH_GATE_REQUIRED",
                format!(
                    "{goal_id} closes batch {}; pass --quality-gate-json with the batch gate",
                    batch.batch_id
                ),
            )
            .with_details(json!({ "batchId": batch.batch_id })));
        }
    }
    criteria_gate(plan, goal_id, is_final, closing)
}

fn complete(
    ctx: &Ctx,
    plan: &mut Plan,
    input: &Input,
    evidence: &str,
    now: &str,
) -> UlwResult<(Outcome, Vec<LedgerEntry>)> {
    let goal_id = input.goal_id.as_str();
    let is_final = rules::is_final_candidate(plan, goal_id);
    let closing: Option<ValidationBatch> = batches::batch_closed_by(plan, goal_id).cloned();

    // An unparsable driver snapshot is an argument error: it is reported before the batch and
    // criteria preconditions, so one round trip fixes it. Only quality-gate defects (step 4) are
    // reported together with it.
    if let Err(error) = preconditions(plan, goal_id, is_final, closing.as_ref(), input) {
        return Err(input.snapshot_error.clone().unwrap_or(error));
    }

    let (expected, accepted) = {
        let story = plan
            .story(goal_id)
            .ok_or_else(|| goal_not_found("ulw_loop_goal_not_found", goal_id))?;
        (
            rules::expected_objective(plan, Some(story)),
            rules::accepted_objectives(plan, Some(story)),
        )
    };
    let reconciliation = driver::reconcile(
        plan,
        &expected,
        &accepted,
        input.snapshot.as_ref(),
        is_final,
    );

    let mut checked_gate: Option<Value> = None;
    let mut gate_failure: Option<UlwError> = None;
    if is_final || closing.is_some() {
        match validated_gate(ctx, plan, goal_id, input, closing.as_ref()) {
            Ok(value) => checked_gate = Some(value),
            Err(error) => gate_failure = Some(error),
        }
    }
    match (gate_failure, input.snapshot_error.clone()) {
        (Some(gate_err), Some(snapshot_err))
            if gate_err.code == "ULW_LOOP_QUALITY_GATE_INVALID" =>
        {
            return Err(gate::merge_errors(gate_err, snapshot_err));
        }
        (Some(gate_err), _) => return Err(gate_err),
        (None, Some(snapshot_err)) => return Err(snapshot_err),
        (None, None) => {}
    }

    let mut ledger_evidence = evidence.to_owned();
    if ctx.surface == Surface::Lazycodex
        && let Some(checked) = &checked_gate
        && checked
            .pointer("/codeReview/codeQualityStatus")
            .and_then(Value::as_str)
            == Some("WATCH")
    {
        let note = checked
            .pointer("/codeReview/evidence")
            .and_then(Value::as_str)
            .unwrap_or_default();
        ledger_evidence.push_str(&format!(" | codeQuality=WATCH: {note}"));
    }

    {
        let story = plan
            .story_mut(goal_id)
            .ok_or_else(|| goal_not_found("ulw_loop_goal_not_found", goal_id))?;
        story.status = "complete".to_owned();
        story.completed_at = Some(now.to_owned());
        story.evidence = Some(evidence.to_owned());
        story.clear_blocker_fields();
        story.updated_at = now.to_owned();
    }
    if plan.active_goal_id.as_deref() == Some(goal_id) {
        plan.active_goal_id = None;
    }
    plan.updated_at = now.to_owned();
    if is_final {
        plan.aggregate_completion = Some(AggregateCompletion {
            status: "complete".to_owned(),
            completed_at: now.to_owned(),
            evidence: evidence.to_owned(),
            codex_goal: input.snapshot.as_ref().map(|snapshot| snapshot.raw.clone()),
        });
    }

    let mut entry = LedgerEntry::new(
        if is_final {
            "aggregate_completed"
        } else {
            "goal_completed"
        },
        now,
    )
    .goal(goal_id)
    .status("complete");
    entry.evidence = Some(json!(ledger_evidence));
    entry.codex_goal = input.snapshot.as_ref().map(|snapshot| snapshot.raw.clone());
    entry.quality_gate = checked_gate.map(|mut checked| {
        checked["surface"] = json!(ctx.surface.name());
        checked
    });
    let mut entries = vec![entry];
    if let Some(batch) = &closing {
        entries.push(
            LedgerEntry::new("batch_closed", now)
                .goal(goal_id)
                .message(batch.batch_id.clone()),
        );
    }

    let mut next = None;
    if !is_final && input.advance {
        let (step, started) = next_step(plan, false, now);
        entries.extend(started);
        next = Some(step);
    }
    let mut next_actions = reconciliation.next_actions;
    if is_final {
        next_actions.insert(
            0,
            "The aggregate plan is complete. If the driver goal is not marked complete yet, call update_goal with status complete now."
                .to_owned(),
        );
    }
    Ok((
        Outcome {
            final_aggregate: is_final,
            next,
            warnings: reconciliation.warnings,
            next_actions,
        },
        entries,
    ))
}

/// Criteria that do not pass: `(story, criterion, status)`.
fn failing_criteria(story: &Story) -> Vec<(String, String, String)> {
    story
        .success_criteria
        .iter()
        .filter(|criterion| !criterion.is_pass())
        .map(|criterion| {
            (
                story.id.clone(),
                criterion.id.clone(),
                criterion.status.clone(),
            )
        })
        .collect()
}

fn criteria_error(goal_id: &str, failing: Vec<(String, String, String)>) -> UlwError {
    let listed: Vec<String> = failing
        .iter()
        .map(|(story, criterion, status)| format!("{story}/{criterion} ({status})"))
        .collect();
    let unresolved: Vec<Value> = failing
        .iter()
        .map(|(story, criterion, status)| {
            json!({ "goalId": story, "id": criterion, "status": status })
        })
        .collect();
    UlwError::new(
        "ulw_loop_criteria_not_all_pass",
        format!(
            "{goal_id} cannot be completed yet; criteria not passing: {}",
            listed.join(", ")
        ),
    )
    .with_details(json!({ "unresolved": unresolved }))
}

fn criteria_gate(
    plan: &Plan,
    goal_id: &str,
    is_final: bool,
    closing: Option<&ValidationBatch>,
) -> UlwResult<()> {
    let story = plan
        .story(goal_id)
        .ok_or_else(|| goal_not_found("ulw_loop_goal_not_found", goal_id))?;
    if is_final {
        let own = failing_criteria(story);
        if !own.is_empty() {
            return Err(criteria_error(goal_id, own));
        }
        // Stories replaced by others hand their obligations to the replacements.
        let everywhere: Vec<(String, String, String)> = plan
            .goals
            .iter()
            .filter(|other| !other.is_superseded())
            .flat_map(failing_criteria)
            .collect();
        if !everywhere.is_empty() {
            return Err(criteria_error(goal_id, everywhere));
        }
        let open: Vec<String> = plan
            .validation_batches
            .iter()
            .filter(|batch| closing.is_none_or(|own| own.batch_id != batch.batch_id))
            .filter(|batch| !batches::is_closed(plan, batch))
            .map(|batch| batch.batch_id.clone())
            .collect();
        if !open.is_empty() {
            return Err(UlwError::new(
                "ULW_LOOP_VALIDATION_BATCH_OPEN",
                format!("validation batches still open: {}", open.join(", ")),
            )
            .with_details(json!({ "batchIds": open })));
        }
    } else if plan.is_aggregate() {
        match rules::essential_set(story) {
            None => {
                return Err(UlwError::new(
                    "ulw_loop_criteria_not_all_pass",
                    format!(
                        "{goal_id} has no essential criteria and no happy criterion to complete on"
                    ),
                )
                .with_details(json!({ "unresolved": [] })));
            }
            Some(essential) => {
                let failing: Vec<(String, String, String)> = essential
                    .iter()
                    .filter(|criterion| !criterion.is_pass())
                    .map(|criterion| {
                        (
                            story.id.clone(),
                            criterion.id.clone(),
                            criterion.status.clone(),
                        )
                    })
                    .collect();
                if !failing.is_empty() {
                    return Err(criteria_error(goal_id, failing));
                }
            }
        }
    } else {
        let failing = failing_criteria(story);
        if !failing.is_empty() {
            return Err(criteria_error(goal_id, failing));
        }
    }
    Ok(())
}

fn validated_gate(
    ctx: &Ctx,
    plan: &Plan,
    goal_id: &str,
    input: &Input,
    closing: Option<&ValidationBatch>,
) -> UlwResult<Value> {
    let parsed = match &input.gate_arg {
        Some(arg) => Some(gate::parse_gate_arg(arg, &ctx.paths.repo_root)?),
        None => None,
    };
    let story = plan
        .story(goal_id)
        .ok_or_else(|| goal_not_found("ulw_loop_goal_not_found", goal_id))?;
    let context = GateContext {
        surface: ctx.surface,
        repo_root: ctx.paths.repo_root.clone(),
        attempt_dir: plan
            .layout_v2()
            .then(|| rules::attempt_dir(&ctx.paths.sid, story)),
    };
    let validated = gate::validate(parsed.as_ref(), &context)?;
    if let Some(batch) = closing {
        batches::check_batch_gate(plan, batch, &validated)?;
    }
    Ok(validated)
}

fn fail_or_block(
    plan: &mut Plan,
    input: &Input,
    evidence: &str,
    now: &str,
    sid: &str,
) -> UlwResult<(Outcome, Vec<LedgerEntry>)> {
    let goal_id = input.goal_id.as_str();
    let class = rules::classify_blocker(evidence);
    let occurrences = class.as_ref().map(|class| {
        plan.goals
            .iter()
            .filter(|story| {
                story.id != goal_id
                    && story.blocker_signature.as_deref() == Some(class.signature.as_str())
            })
            .count() as u64
            + 1
    });
    let needs_decision = occurrences.is_some_and(|count| count >= rules::DECISION_THRESHOLD);
    let status = if needs_decision {
        "needs_user_decision"
    } else {
        input.status.as_str()
    };
    {
        let story = plan
            .story_mut(goal_id)
            .ok_or_else(|| goal_not_found("ulw_loop_goal_not_found", goal_id))?;
        story.clear_blocker_fields();
        story.status = status.to_owned();
        story.updated_at = now.to_owned();
        if status == "failed" || needs_decision {
            story.failed_at = Some(now.to_owned());
            story.failure_reason = Some(evidence.to_owned());
        }
        if status == "blocked" || needs_decision {
            story.blocked_reason = Some(evidence.to_owned());
        }
        if let Some(class) = &class {
            story.blocker_signature = Some(class.signature.clone());
            story.blocker_occurrence_count = occurrences;
            story.required_external_decision = Some(class.required_decision.clone());
        }
        story.non_retriable = needs_decision;
    }
    if plan.active_goal_id.as_deref() == Some(goal_id) {
        plan.active_goal_id = None;
    }
    plan.updated_at = now.to_owned();

    let kind = if needs_decision {
        "goal_needs_user_decision"
    } else if status == "blocked" {
        "goal_blocked"
    } else {
        "goal_failed"
    };
    let mut entry = LedgerEntry::new(kind, now).goal(goal_id).status(status);
    entry.evidence = Some(json!(evidence));
    entry.codex_goal = input.snapshot.as_ref().map(|snapshot| snapshot.raw.clone());
    entry.blocker_signature = class.as_ref().map(|class| class.signature.clone());
    entry.blocker_occurrence_count = occurrences;
    entry.required_external_decision = class.as_ref().map(|class| class.required_decision.clone());

    let next_actions = if needs_decision {
        let story = plan
            .story(goal_id)
            .ok_or_else(|| goal_not_found("ulw_loop_goal_not_found", goal_id))?;
        vec![handoff::handoff(story)]
    } else if status == "blocked" {
        vec![format!(
            "{goal_id} is blocked: resolve the blocker, or reshape the plan with `{}`.",
            handoff::command(
                sid,
                "steer",
                "--kind mark_blocked_superseded --goal-id <id> --evidence \"<why>\" --rationale \"<why>\""
            )
        )]
    } else {
        vec![format!(
            "{goal_id} failed: retry it with `{}`.",
            handoff::command(sid, "complete-goals", "--retry-failed")
        )]
    };
    Ok((
        Outcome {
            final_aggregate: false,
            next: None,
            warnings: Vec::new(),
            next_actions,
        },
        vec![entry],
    ))
}

fn print_template(ctx: &Ctx, args: &Args) -> UlwResult<Reply> {
    let plan = store::require(&ctx.paths)?.plan;
    let sid = &ctx.paths.sid;
    let target = match args.required("goal-id") {
        Some(id) => Some(
            plan.story(&id)
                .ok_or_else(|| goal_not_found("ULW_LOOP_GOAL_NOT_FOUND", &id))?,
        ),
        None => plan.active_story(),
    };
    let attempt_dir = match target {
        Some(story) if plan.layout_v2() => Some(rules::attempt_dir(sid, story)),
        _ => None,
    };
    let artifacts_dir = attempt_dir
        .clone()
        .unwrap_or_else(|| ".omo/evidence".to_owned());
    let objective = rules::expected_objective(&plan, target);
    let objective = if objective.is_empty() {
        "<replace:the plan's codexObjective>".to_owned()
    } else {
        objective
    };
    let mut doc = json!({
        "ok": true,
        "qualityGateTemplate": gate::template(ctx.surface, &artifacts_dir),
        "codexGoalTemplate": { "goal": { "objective": objective, "status": "complete" } },
        "guidance": guidance(ctx.surface, attempt_dir.as_deref()),
    });
    if let Some(dir) = &attempt_dir {
        doc["attemptDir"] = json!(dir);
    }
    let mut shown = doc.clone();
    if let Value::Object(fields) = &mut shown {
        fields.remove("ok");
    }
    Ok(Reply::ok(doc, format!("{shown:#}")))
}

fn guidance(surface: Surface, attempt_dir: Option<&str>) -> String {
    let mut text = String::from(
        "Replace every <replace:...> placeholder in qualityGateTemplate with real content, and point each artifact path and reportPath at a real, non-empty file. The objective in codexGoalTemplate must equal the plan's codexObjective verbatim; a passing snapshot looks like {\"goal\":{\"objective\":\"<codexObjective>\",\"status\":\"complete\"}}. A passing gate has four parts: manualQa (status passed, with artifactRefs, surfaceEvidence and adversarialCases), gateReview (recommendation APPROVE, no blockers), iteration (a full rerun that passed) and criteriaCoverage (every criterion counted and passing).",
    );
    match attempt_dir {
        Some(dir) => text.push_str(&format!(" Artifacts must live inside {dir}.")),
        None => text.push_str(" This plan keeps its artifacts under .omo/evidence/."),
    }
    if surface == Surface::Lazycodex {
        text.push_str(&format!(
            " Accepted by values on this surface: manualQa.by is one of {}; gateReview.by is one of {}; an optional codeReview.by is one of {}.",
            surface.manual_qa_by().join(", "),
            surface.gate_review_by().join(", "),
            surface.code_review_by().join(", ")
        ));
    }
    text
}
