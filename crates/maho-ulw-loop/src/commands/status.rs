//! `status`: the current plan, its summary and the runnable next actions. Read-only.

use super::{Ctx, Reply, status_text};
use crate::args::Args;
use crate::error::UlwResult;
use crate::handoff;
use crate::model::to_json;
use crate::rules;
use crate::store;
use crate::tree;
use serde_json::json;

pub fn run(ctx: &Ctx, _args: &Args) -> UlwResult<Reply> {
    let plan = store::require(&ctx.paths)?.plan;
    let sid = &ctx.paths.sid;
    let next_actions = handoff::status_actions(&plan, sid);
    let mut json = json!({
        "ok": true,
        "plan": to_json(&plan)?,
        "summary": rules::summary(&plan),
        "nextActions": next_actions,
        "evidenceRoot": rules::evidence_root(sid),
    });
    if plan.layout_v2()
        && let Some(story) = plan.active_story()
    {
        json["currentAttemptDir"] = json!(rules::attempt_dir(sid, story));
    }
    let warnings = tree::warnings(&plan, tree::head_tree(&ctx.paths.repo_root).as_deref());
    let mut text = status_text(&plan);
    if !warnings.is_empty() {
        text.push_str("\nwarnings:");
        for warning in &warnings {
            text.push_str(&format!("\n- {warning}"));
        }
        json["warnings"] = json!(warnings);
    }
    text.push_str("\nnext:");
    for action in &next_actions {
        text.push_str(&format!("\n- {action}"));
    }
    Ok(Reply::ok(json, text))
}
