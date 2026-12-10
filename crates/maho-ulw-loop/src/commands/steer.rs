//! `steer`: builds one proposal from flags (or a batch from `--proposals-json`), applies it under
//! the lock and reports how it ended.

use super::{Ctx, Reply, status_text};
use crate::args::{Args, JsonInputError, json_or_path};
use crate::error::{UlwError, UlwResult};
use crate::model::{Plan, now_rfc3339, to_json};
use crate::steer::{self, Applied, Item, KINDS, SOURCES};
use crate::store;
use serde_json::{Map, Value, json};

const KIND_FLAGS: [(&str, &str); 7] = [
    ("add_subgoal", "--title --objective"),
    ("split_subgoal", "--goal-id --children <json-or-path>"),
    ("reorder_pending", "--order <json-or-path>"),
    (
        "revise_pending_wording",
        "--goal-id plus --title and/or --objective",
    ),
    (
        "revise_criterion",
        "--goal-id --criterion-id plus --scenario, --expected-evidence and/or --user-model",
    ),
    ("annotate_ledger", "no kind flags"),
    (
        "mark_blocked_superseded",
        "--goal-id [--replacements <json-or-path>] [--blocked-reason <text>]",
    ),
];

pub fn run(ctx: &Ctx, args: &Args) -> UlwResult<Reply> {
    let (items, batch) = parse_items(ctx, args)?;
    let now = now_rfc3339();
    let mutation = store::mutate(&ctx.paths, ctx.lock_wait, |plan, ledger| {
        let mut applied = steer::apply(plan, ledger, &items, batch, &now)?;
        let entries = std::mem::take(&mut applied.entries);
        Ok((applied, entries))
    })?;
    let applied = mutation.value;
    let plan = mutation.plan;
    let code = if applied.accepted { 0 } else { 1 };
    let (json, text) = if batch {
        batch_reply(&applied, &plan)?
    } else {
        single_reply(&applied, &items, &plan)?
    };
    Ok(Reply { json, text, code })
}

fn json_input_error(flag: &str, error: &JsonInputError) -> UlwError {
    UlwError::new("ULW_LOOP_JSON_INPUT_INVALID", error.describe(flag))
}

fn field_required(flag: &str) -> UlwError {
    UlwError::new(
        "ULW_LOOP_STEERING_FIELD_REQUIRED",
        format!("{flag} needs a non-empty value for this kind of proposal"),
    )
    .with_details(json!({ "flag": flag }))
}

fn kind_help() -> String {
    let kinds: Vec<String> = KIND_FLAGS
        .iter()
        .map(|(kind, flags)| format!("{kind} ({flags})"))
        .collect();
    format!(
        "Allowed kinds and their flags (every kind also needs --evidence and --rationale): {}.",
        kinds.join("; ")
    )
}

fn parse_items(ctx: &Ctx, args: &Args) -> UlwResult<(Vec<Item>, bool)> {
    if args.has_flag_form("proposals-json") {
        if args.has_flag_form("kind") {
            return Err(UlwError::new(
                "ULW_LOOP_STEERING_BATCH_CONFLICT",
                "--kind and --proposals-json cannot be combined: pass one proposal through flags, or a batch through --proposals-json",
            ));
        }
        return Ok((batch_items(ctx, args)?, true));
    }
    Ok((vec![single_item(ctx, args)?], false))
}

fn batch_items(ctx: &Ctx, args: &Args) -> UlwResult<Vec<Item>> {
    let array_required = || {
        UlwError::new(
            "ULW_LOOP_STEERING_BATCH_ARRAY_REQUIRED",
            "--proposals-json needs a non-empty JSON array of proposals, inline or as a file path",
        )
    };
    let value = args.required("proposals-json").ok_or_else(array_required)?;
    let parsed = json_or_path(&value, &ctx.paths.repo_root)
        .map_err(|error| json_input_error("--proposals-json", &error))?;
    let Value::Array(values) = parsed else {
        return Err(array_required());
    };
    if values.is_empty() {
        return Err(array_required());
    }
    let mut items = Vec::with_capacity(values.len());
    for (index, value) in values.into_iter().enumerate() {
        let item = Item::from_value(value).map_err(|reason| {
            UlwError::new(
                "ULW_LOOP_STEERING_BATCH_ITEM_INVALID",
                format!("proposal {index} is not a valid proposal object: {reason}"),
            )
            .with_details(json!({ "index": index }))
        })?;
        items.push(item);
    }
    Ok(items)
}

fn json_array(ctx: &Ctx, args: &Args, flag: &str) -> UlwResult<Vec<Value>> {
    let value = args
        .required(flag)
        .ok_or_else(|| field_required(&format!("--{flag}")))?;
    let label = format!("--{flag}");
    let parsed = json_or_path(&value, &ctx.paths.repo_root)
        .map_err(|error| json_input_error(&label, &error))?;
    match parsed {
        Value::Array(values) => Ok(values),
        _ => Err(UlwError::new(
            "ULW_LOOP_STEERING_JSON_ARRAY_REQUIRED",
            format!("{label} must be a JSON array"),
        )),
    }
}

fn children(ctx: &Ctx, args: &Args, flag: &str) -> UlwResult<Vec<Value>> {
    let values = json_array(ctx, args, flag)?;
    for (index, child) in values.iter().enumerate() {
        let named = |key: &str| {
            child
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
        };
        if !(named("title") && named("objective")) {
            return Err(UlwError::new(
                "ULW_LOOP_STEERING_CHILD_INVALID",
                format!("--{flag} item {index} needs a non-empty title and objective"),
            )
            .with_details(json!({ "index": index })));
        }
    }
    Ok(values)
}

fn single_item(ctx: &Ctx, args: &Args) -> UlwResult<Item> {
    let Some(kind) = args.required("kind") else {
        return Err(UlwError::new(
            "ULW_LOOP_STEERING_KIND_REQUIRED",
            format!("steer needs --kind <kind>. {}", kind_help()),
        ));
    };
    if !KINDS.contains(&kind.as_str()) {
        return Err(UlwError::new(
            "ULW_LOOP_STEERING_KIND_INVALID",
            format!("unknown steering kind \"{kind}\". {}", kind_help()),
        )
        .with_details(json!({ "kind": kind })));
    }
    let source = args.required("source").unwrap_or_else(|| "cli".to_owned());
    if !SOURCES.contains(&source.as_str()) {
        return Err(UlwError::new(
            "ULW_LOOP_STEERING_SOURCE_INVALID",
            format!(
                "unknown steering source \"{source}\"; use one of {}",
                SOURCES.join(", ")
            ),
        )
        .with_details(json!({ "source": source })));
    }
    let evidence = args
        .required("evidence")
        .ok_or_else(|| field_required("--evidence"))?;
    let rationale = args
        .required("rationale")
        .ok_or_else(|| field_required("--rationale"))?;
    let goal_id = args.required("goal-id").or_else(|| args.required("goal"));
    let goal_required = || {
        UlwError::new(
            "ULW_LOOP_GOAL_ID_REQUIRED",
            format!("--kind {kind} needs --goal-id <story id>"),
        )
    };

    let mut object = Map::new();
    object.insert("kind".to_owned(), json!(kind));
    object.insert("source".to_owned(), json!(source));
    object.insert("evidence".to_owned(), json!(evidence));
    object.insert("rationale".to_owned(), json!(rationale));
    if let Some(key) = args.required("idempotency-key") {
        object.insert("idempotencyKey".to_owned(), json!(key));
    }
    match kind.as_str() {
        "add_subgoal" => {
            let title = args
                .required("title")
                .ok_or_else(|| field_required("--title"))?;
            let objective = args
                .required("objective")
                .ok_or_else(|| field_required("--objective"))?;
            object.insert("title".to_owned(), json!(title));
            object.insert("objective".to_owned(), json!(objective));
        }
        "split_subgoal" => {
            let goal = goal_id.ok_or_else(goal_required)?;
            object.insert("goalId".to_owned(), json!(goal));
            object.insert(
                "childGoals".to_owned(),
                json!(children(ctx, args, "children")?),
            );
        }
        "reorder_pending" => {
            let order = json_array(ctx, args, "order")?;
            if order.iter().any(|id| !id.is_string()) {
                return Err(UlwError::new(
                    "ULW_LOOP_STEERING_STRING_ARRAY_REQUIRED",
                    "--order must be a JSON array of story id strings",
                ));
            }
            object.insert("pendingOrder".to_owned(), json!(order));
        }
        "revise_pending_wording" => {
            let goal = goal_id.ok_or_else(goal_required)?;
            let title = args.required("title");
            let objective = args.required("objective");
            if title.is_none() && objective.is_none() {
                return Err(UlwError::new(
                    "ULW_LOOP_STEERING_UPDATE_REQUIRED",
                    "revise_pending_wording needs --title and/or --objective",
                ));
            }
            object.insert("goalId".to_owned(), json!(goal));
            if let Some(title) = title {
                object.insert("revisedTitle".to_owned(), json!(title));
            }
            if let Some(objective) = objective {
                object.insert("revisedObjective".to_owned(), json!(objective));
            }
        }
        "revise_criterion" => {
            let goal = goal_id.ok_or_else(goal_required)?;
            let criterion = args
                .required("criterion-id")
                .ok_or_else(|| field_required("--criterion-id"))?;
            let scenario = args.required("scenario");
            let expected = args.required("expected-evidence");
            let model = args.required("user-model");
            if scenario.is_none() && expected.is_none() && model.is_none() {
                return Err(UlwError::new(
                    "ULW_LOOP_STEERING_UPDATE_REQUIRED",
                    "revise_criterion needs --scenario, --expected-evidence and/or --user-model",
                ));
            }
            object.insert("goalId".to_owned(), json!(goal));
            object.insert("criterionId".to_owned(), json!(criterion));
            if let Some(scenario) = scenario {
                object.insert("scenario".to_owned(), json!(scenario));
            }
            if let Some(expected) = expected {
                object.insert("expectedEvidence".to_owned(), json!(expected));
            }
            if let Some(model) = model {
                object.insert("userModel".to_owned(), json!(model));
            }
        }
        "annotate_ledger" => {
            if let Some(goal) = goal_id {
                object.insert("goalId".to_owned(), json!(goal));
            }
        }
        _ => {
            let goal = goal_id.ok_or_else(goal_required)?;
            object.insert("goalId".to_owned(), json!(goal));
            if args.has_flag_form("replacements") {
                object.insert(
                    "childGoals".to_owned(),
                    json!(children(ctx, args, "replacements")?),
                );
            }
            if let Some(reason) = args.required("blocked-reason") {
                object.insert("blockedReason".to_owned(), json!(reason));
            }
        }
    }
    Item::from_value(Value::Object(object)).map_err(|reason| {
        UlwError::new(
            "ULW_LOOP_STEERING_BATCH_ITEM_INVALID",
            format!("the proposal built from the flags is not valid: {reason}"),
        )
    })
}

fn single_reply(applied: &Applied, items: &[Item], plan: &Plan) -> UlwResult<(Value, String)> {
    let Some(result) = applied.results.first() else {
        return Err(UlwError::new(
            "ULW_LOOP_STEERING_BATCH_ARRAY_REQUIRED",
            "no proposal was given",
        ));
    };
    let outcome = if result.deduped {
        "deduped"
    } else if result.accepted {
        "accepted"
    } else {
        "rejected"
    };
    let json = json!({
        "ok": result.accepted,
        "accepted": result.accepted,
        "rejectedReasons": result.rejected_reasons,
        "deduped": result.deduped,
        "audit": result.audit,
        "plan": to_json(plan)?,
    });
    let mut text = format!("ulw-loop steer: {outcome} {}", result.kind);
    for reason in &result.rejected_reasons {
        text.push_str(&format!("\n- {reason}"));
    }
    if let Some(key) = items
        .first()
        .and_then(|item| item.proposal.idempotency_key.as_deref())
    {
        text.push_str(&format!("\nidempotency key: {key}"));
    }
    text.push('\n');
    text.push_str(&status_text(plan));
    Ok((json, text))
}

fn batch_reply(applied: &Applied, plan: &Plan) -> UlwResult<(Value, String)> {
    let results: Vec<Value> = applied
        .results
        .iter()
        .map(|result| {
            json!({
                "accepted": result.accepted,
                "deduped": result.deduped,
                "audit": result.audit,
                "rejectedReasons": result.rejected_reasons,
            })
        })
        .collect();
    let lines = applied.rejected_lines();
    let json = json!({
        "ok": applied.accepted,
        "accepted": applied.accepted,
        "rejectedReasons": lines,
        "results": results,
        "plan": to_json(plan)?,
    });
    let count = applied.results.len();
    let mut text = if applied.accepted {
        let deduped = applied
            .results
            .iter()
            .filter(|result| result.deduped)
            .count();
        format!("ulw-loop steer: accepted {count} proposals ({deduped} deduped)")
    } else {
        format!("ulw-loop steer: rejected a batch of {count} proposals")
    };
    for line in &lines {
        text.push_str(&format!("\n- {line}"));
    }
    text.push('\n');
    text.push_str(&status_text(plan));
    Ok((json, text))
}
