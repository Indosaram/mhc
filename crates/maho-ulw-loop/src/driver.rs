//! Driver goal snapshots (`--codex-goal-json`, the output of `get_goal`) and their reconciliation
//! with the plan. Reconciliation never blocks a checkpoint; it only returns advice and warnings.

use crate::args::json_or_path;
use crate::error::{UlwError, UlwResult};
use crate::model::Plan;
use crate::rules::collapse_ws;
use serde_json::Value;
use std::path::Path;

/// Stable prefix of the objective-mismatch warning (interface token).
pub const OBJECTIVE_DIFFERS_PREFIX: &str = "driver_objective_differs:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverStatus {
    Complete,
    Cancelled,
    Failed,
    Paused,
    UsageLimited,
    BudgetLimited,
    Active,
    Unknown,
}

impl DriverStatus {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "complete" | "completed" | "done" => Self::Complete,
            "cancelled" | "canceled" => Self::Cancelled,
            "failed" | "failure" => Self::Failed,
            "paused" => Self::Paused,
            "usage_limited" => Self::UsageLimited,
            "budget_limited" => Self::BudgetLimited,
            "active" | "in_progress" | "pending" | "running" => Self::Active,
            _ => Self::Unknown,
        }
    }
}

/// What a snapshot says about the driver goal.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub raw: Value,
    pub objective: Option<String>,
    pub status: DriverStatus,
}

impl Snapshot {
    pub fn from_value(raw: Value) -> Self {
        let goal = match raw.get("goal") {
            Some(Value::Null) | Some(Value::Bool(false)) => None,
            Some(goal @ Value::Object(_)) => Some(goal.clone()),
            _ => Some(raw.clone()),
        };
        let lookup = |key: &str| -> Option<String> {
            goal.as_ref()
                .and_then(|goal| goal.get(key))
                .or_else(|| raw.get(key))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let objective = if goal.is_none() {
            None
        } else {
            ["objective", "goal", "description", "title"]
                .iter()
                .find_map(|key| lookup(*key))
        };
        let status = if goal.is_none() {
            DriverStatus::Unknown
        } else {
            lookup("status").map_or(DriverStatus::Unknown, |status| DriverStatus::parse(&status))
        };
        Self {
            raw,
            objective,
            status,
        }
    }

    pub fn available(&self) -> bool {
        self.objective.is_some() || self.status != DriverStatus::Unknown
    }
}

/// Parses a `--codex-goal-json` value; unusable input is `CODEX_GOAL_SNAPSHOT_ERROR`.
pub fn parse_snapshot_arg(value: &str, repo_root: &Path) -> UlwResult<Snapshot> {
    json_or_path(value, repo_root)
        .map(Snapshot::from_value)
        .map_err(|error| {
            UlwError::new(
                "CODEX_GOAL_SNAPSHOT_ERROR",
                format!(
                    "{}. Pass the get_goal output as inline JSON or a path to a JSON file.",
                    error.describe("--codex-goal-json")
                ),
            )
        })
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reconciliation {
    pub next_actions: Vec<String>,
    pub warnings: Vec<String>,
}

/// Compares the snapshot with the expected objective. A first-time mismatch is warned about and
/// acknowledged in the plan so the same objective is warned about once.
pub fn reconcile(
    plan: &mut Plan,
    expected: &str,
    accepted: &[String],
    snapshot: Option<&Snapshot>,
    final_aggregate: bool,
) -> Reconciliation {
    let mut out = Reconciliation::default();
    let Some(snapshot) = snapshot.filter(|snapshot| snapshot.available()) else {
        out.next_actions.push(format!(
            "Call get_goal; if no goal is active, call create_goal with this objective verbatim: {expected}"
        ));
        return out;
    };
    if let Some(objective) = &snapshot.objective {
        let normalized = collapse_ws(objective);
        if !accepted.contains(&normalized)
            && !plan.acknowledged_driver_objectives.contains(&normalized)
        {
            out.warnings.push(format!(
                "{OBJECTIVE_DIFFERS_PREFIX} expected \"{}\", got \"{normalized}\".",
                collapse_ws(expected)
            ));
            plan.acknowledged_driver_objectives.push(normalized);
        }
    }
    match snapshot.status {
        DriverStatus::Paused | DriverStatus::UsageLimited | DriverStatus::BudgetLimited => {
            out.next_actions.push(
                "The driver goal is paused or out of budget: resume it or raise its budget before continuing."
                    .to_owned(),
            );
        }
        DriverStatus::Complete if !final_aggregate => {
            out.next_actions.push(format!(
                "The driver goal was closed before the plan finished; call create_goal again with this objective verbatim: {expected}"
            ));
        }
        _ => {}
    }
    out
}
