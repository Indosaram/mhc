//! Validation batches: groups of stories closed together by their final story.

use crate::args::json_or_path;
use crate::error::{UlwError, UlwResult};
use crate::model::{Plan, ValidationBatch};
use crate::rules::is_resolved;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;

fn invalid(message: impl Into<String>) -> UlwError {
    UlwError::new("ULW_LOOP_VALIDATION_BATCH_INVALID", message)
}

/// Parses and checks `--validation-batch-json` against the story ids created from the brief.
pub fn parse_batches(
    value: &str,
    repo_root: &Path,
    story_ids: &[String],
) -> UlwResult<Vec<ValidationBatch>> {
    let parsed = json_or_path(value, repo_root)
        .map_err(|error| invalid(error.describe("--validation-batch-json")))?;
    let Value::Array(items) = parsed else {
        return Err(invalid(
            "--validation-batch-json must be a JSON array of batches",
        ));
    };
    let mut batches: Vec<ValidationBatch> = Vec::new();
    let mut seen_members: HashSet<String> = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        let Value::Object(object) = item else {
            return Err(invalid(format!("batch {index} is not an object")));
        };
        let text = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        let batch_id =
            text("batchId").ok_or_else(|| invalid(format!("batch {index} has no batchId")))?;
        let final_goal_id = text("finalGoalId")
            .ok_or_else(|| invalid(format!("batch {batch_id} has no finalGoalId")))?;
        let members: Vec<String> = object
            .get("memberIds")
            .and_then(Value::as_array)
            .map(|members| {
                members
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|member| member.trim().to_owned())
                    .collect()
            })
            .unwrap_or_default();
        if members.len() < 2 {
            return Err(invalid(format!(
                "batch {batch_id} needs at least two memberIds"
            )));
        }
        if batches.iter().any(|batch| batch.batch_id == batch_id) {
            return Err(invalid(format!("batch id {batch_id} is used twice")));
        }
        let mut own: HashSet<&str> = HashSet::new();
        for member in &members {
            if !own.insert(member.as_str()) {
                return Err(invalid(format!("batch {batch_id} lists {member} twice")));
            }
        }
        if !members.contains(&final_goal_id) {
            return Err(UlwError::new(
                "ULW_LOOP_VALIDATION_BATCH_FINAL_NOT_MEMBER",
                format!("batch {batch_id}: finalGoalId {final_goal_id} is not one of its members"),
            )
            .with_details(json!({ "batchId": batch_id, "finalGoalId": final_goal_id })));
        }
        for member in &members {
            if !story_ids.contains(member) {
                return Err(UlwError::new(
                    "ULW_LOOP_VALIDATION_BATCH_MEMBER_UNKNOWN",
                    format!("batch {batch_id}: {member} is not a story created from the brief"),
                )
                .with_details(json!({ "batchId": batch_id, "memberId": member })));
            }
            if !seen_members.insert(member.clone()) {
                return Err(UlwError::new(
                    "ULW_LOOP_VALIDATION_BATCH_OVERLAP",
                    format!("{member} belongs to more than one validation batch"),
                )
                .with_details(json!({ "memberId": member })));
            }
        }
        batches.push(ValidationBatch {
            batch_id,
            member_ids: members,
            final_goal_id,
        });
    }
    Ok(batches)
}

/// The batch this story closes, if it is a batch's final story.
pub fn batch_closed_by<'a>(plan: &'a Plan, goal_id: &str) -> Option<&'a ValidationBatch> {
    plan.validation_batches
        .iter()
        .find(|batch| batch.final_goal_id == goal_id)
}

/// A batch is closed when its final story is resolved.
pub fn is_closed(plan: &Plan, batch: &ValidationBatch) -> bool {
    plan.story(&batch.final_goal_id)
        .is_some_and(|story| is_resolved(plan, story))
}

/// Members other than the final story that are still unresolved.
pub fn open_members(plan: &Plan, batch: &ValidationBatch) -> Vec<String> {
    batch
        .member_ids
        .iter()
        .filter(|id| **id != batch.final_goal_id)
        .filter(|id| !plan.story(id).is_some_and(|story| is_resolved(plan, story)))
        .cloned()
        .collect()
}

/// Every member criterion must pass, and the gate's coverage counts must equal the members' totals.
pub fn check_batch_gate(plan: &Plan, batch: &ValidationBatch, gate: &Value) -> UlwResult<()> {
    let mut pending: Vec<String> = Vec::new();
    let mut total = 0u64;
    let mut pass = 0u64;
    for member in &batch.member_ids {
        if let Some(story) = plan.story(member) {
            for criterion in &story.success_criteria {
                total += 1;
                if criterion.is_pass() {
                    pass += 1;
                } else {
                    pending.push(format!("{}:{}", story.id, criterion.id));
                }
            }
        }
    }
    if !pending.is_empty() {
        return Err(UlwError::new(
            "ULW_LOOP_VALIDATION_BATCH_CRITERIA_PENDING",
            format!(
                "batch {} cannot close while member criteria are not pass: {}",
                batch.batch_id,
                pending.join(", ")
            ),
        )
        .with_details(json!({ "batchId": batch.batch_id, "pending": pending })));
    }
    let coverage = gate
        .get("qualityGate")
        .unwrap_or(gate)
        .get("criteriaCoverage");
    let actual_total = coverage
        .and_then(|c| c.get("totalCriteria"))
        .and_then(Value::as_f64);
    let actual_pass = coverage
        .and_then(|c| c.get("passCount"))
        .and_then(Value::as_f64);
    if actual_total != Some(total as f64) || actual_pass != Some(pass as f64) {
        return Err(UlwError::new(
            "ULW_LOOP_VALIDATION_BATCH_GATE_MISMATCH",
            format!(
                "batch {}: criteriaCoverage must report totalCriteria {total} and passCount {pass}",
                batch.batch_id
            ),
        )
        .with_details(json!({
            "batchId": batch.batch_id,
            "expected": { "totalCriteria": total, "passCount": pass },
            "actual": { "totalCriteria": actual_total, "passCount": actual_pass },
        })));
    }
    Ok(())
}
