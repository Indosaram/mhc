//! One module per subcommand; [`dispatch`] routes a subcommand word to its handler.

mod checkpoint;
mod complete;
mod create;
mod evidence;
mod goals;
mod status;
mod steer;

use crate::args::Args;
use crate::error::{UlwError, UlwResult};
use crate::gate::Surface;
use crate::model::{LedgerEntry, Plan, to_json};
use crate::store::SessionPaths;
use serde_json::{Value, json};
use std::time::Duration;

/// Everything a subcommand needs besides its own flags.
pub struct Ctx<'a> {
    pub paths: SessionPaths,
    pub surface: Surface,
    pub lock_wait: Duration,
    pub stdin: Option<&'a Result<String, String>>,
}

/// A finished subcommand: the `--json` document, the plain text and the exit code.
pub struct Reply {
    pub json: Value,
    pub text: String,
    pub code: i32,
}

impl Reply {
    pub fn ok(json: Value, text: String) -> Self {
        Self {
            json,
            text,
            code: 0,
        }
    }
}

/// Runs a subcommand; `None` when the word is not a subcommand that works on a plan.
pub fn dispatch(subcommand: &str, ctx: &Ctx, args: &Args) -> Option<UlwResult<Reply>> {
    Some(match subcommand {
        "create-goals" => create::run(ctx, args),
        "status" => status::run(ctx, args),
        "complete-goals" => complete::run(ctx, args),
        "checkpoint" => checkpoint::run(ctx, args),
        "steer" => steer::run(ctx, args),
        "add-goal" => goals::add_goal(ctx, args),
        "criteria" => evidence::criteria(ctx, args),
        "record-evidence" => evidence::record(ctx, args),
        "record-review-blockers" => goals::record_review_blockers(ctx, args),
        _ => return None,
    })
}

/// The JSON of the `index`-th published entry.
pub(crate) fn entry_json(entries: &[LedgerEntry], index: usize) -> UlwResult<Value> {
    Ok(entries
        .get(index)
        .map(to_json)
        .transpose()?
        .unwrap_or(Value::Null))
}

pub(crate) fn goal_not_found(code: &str, goal_id: &str) -> UlwError {
    UlwError::new(code, format!("no story with id \"{goal_id}\" in this plan"))
        .with_details(json!({ "goalId": goal_id }))
}

/// The plain text of `status`: a header, one line per story and a summary line.
pub fn status_text(plan: &Plan) -> String {
    let mut lines = vec!["ulw-loop status".to_owned(), "goals:".to_owned()];
    let mut criteria_total = 0;
    let mut criteria_pass = 0;
    for story in &plan.goals {
        let passing = story
            .success_criteria
            .iter()
            .filter(|criterion| criterion.is_pass())
            .count();
        criteria_total += story.success_criteria.len();
        criteria_pass += passing;
        let marker = if plan.active_goal_id.as_deref() == Some(story.id.as_str()) {
            "*"
        } else {
            "-"
        };
        lines.push(format!(
            "{marker} {} [{}] {} (criteria: {passing}/{})",
            story.id,
            story.status,
            story.title,
            story.success_criteria.len()
        ));
    }
    lines.push(format!(
        "summary: {} stories, criteria: {criteria_pass}/{criteria_total} pass",
        plan.goals.len()
    ));
    lines.join("\n")
}
