//! Read-only view of a ulw-loop plan on disk (`.omo/ulw-loop/<session>/`).
//!
//! The plan is read through the `mhc ulw-loop` store's own reader ([`store::peek_plan`]), so the
//! hook and the CLI always pick the same plan. The hook never writes: unlike a CLI read, a peek
//! does not refresh the materialized views.

use maho_ulw_loop::model::Plan;
use maho_ulw_loop::rules;
use maho_ulw_loop::store::{self, SessionPaths};
use serde_json::json;
use std::path::{Path, PathBuf};

/// Directory under the repo root that holds every session's state.
pub const STATE_ROOT: &str = ".omo/ulw-loop";

/// The directory name for a session id, or `None` when nothing usable is left. This is the
/// `mhc ulw-loop` writer's own function, so the reader and the writer always pick the same directory.
pub use maho_ulw_loop::scope::normalize_session_id;

/// `<cwd>/.omo/ulw-loop/<normalized id>`, when the id normalizes to something.
pub fn session_dir(cwd: &Path, session_id: &str) -> Option<PathBuf> {
    normalize_session_id(session_id).map(|id| cwd.join(STATE_ROOT).join(id))
}

#[derive(Clone, Debug, PartialEq)]
pub enum PlanRead {
    Missing,
    Invalid,
    Plan(Box<Plan>),
}

/// The plan of `session_id` under `cwd`, chosen exactly as the CLI chooses it on read. A session
/// id that normalizes to nothing has no plan.
pub fn read_plan(cwd: &Path, session_id: &str) -> PlanRead {
    let Some(sid) = normalize_session_id(session_id) else {
        return PlanRead::Missing;
    };
    match store::peek_plan(&SessionPaths::new(cwd, &sid)) {
        Ok(Some(plan)) => PlanRead::Plan(Box::new(plan)),
        Ok(None) => PlanRead::Missing,
        Err(_) => PlanRead::Invalid,
    }
}

/// True when the plan still has a story to work on (spec §3 "active incomplete run"): a story
/// that is neither superseded nor steering-blocked, is pending or in progress, and either still
/// has a criterion that does not pass (or none at all) or is the final story whose completing
/// checkpoint, with its quality gate, is still due.
pub fn is_active(plan: &Plan) -> bool {
    if is_complete(plan) {
        return false;
    }
    plan.goals.iter().any(|story| {
        !story.is_superseded()
            && !story.is_steering_blocked()
            && matches!(story.status.as_str(), "pending" | "in_progress")
            && (story.success_criteria.is_empty()
                || story
                    .success_criteria
                    .iter()
                    .any(|criterion| !criterion.is_pass())
                || rules::is_final_candidate(plan, &story.id))
    })
}

/// True when the run reached aggregate completion.
pub fn is_complete(plan: &Plan) -> bool {
    plan.aggregate_completion
        .as_ref()
        .is_some_and(|completion| completion.status == "complete")
}

/// Canonical status text of the plan, used only to notice change between turns.
pub fn status_snapshot(plan: &Plan) -> String {
    json!({"ok": true, "plan": plan, "summary": rules::summary(plan)}).to_string()
}
