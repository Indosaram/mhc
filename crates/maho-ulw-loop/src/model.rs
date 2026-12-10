//! On-disk documents (interface facts): the plan in `goals.json`, its stories and criteria, ledger
//! entries and revision records. Unknown keys are kept through `extra` so a newer writer's fields
//! survive a round trip.

use crate::error::{UlwError, UlwResult};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const STORY_STATUSES: [&str; 7] = [
    "pending",
    "in_progress",
    "complete",
    "failed",
    "blocked",
    "review_blocked",
    "needs_user_decision",
];

pub const USER_MODELS: [&str; 4] = ["happy", "edge", "regression", "adversarial"];

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(default)]
    pub brief: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger_reset_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_layout_version: Option<u64>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub brief_path: String,
    #[serde(default)]
    pub goals_path: String,
    #[serde(default)]
    pub ledger_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_goal_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_objective: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub codex_objective_aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acknowledged_driver_objectives: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregate_completion: Option<AggregateCompletion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_goal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub validation_batches: Vec<ValidationBatch>,
    #[serde(default)]
    pub goals: Vec<Story>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Plan {
    pub fn story(&self, id: &str) -> Option<&Story> {
        self.goals.iter().find(|story| story.id == id)
    }

    pub fn story_mut(&mut self, id: &str) -> Option<&mut Story> {
        self.goals.iter_mut().find(|story| story.id == id)
    }

    /// `aggregate` unless the plan says `per_story` or predates the mode key.
    pub fn is_aggregate(&self) -> bool {
        self.codex_goal_mode.as_deref() == Some("aggregate")
    }

    pub fn mode_name(&self) -> &str {
        if self.is_aggregate() {
            "aggregate"
        } else {
            "per_story"
        }
    }

    pub fn layout_v2(&self) -> bool {
        self.evidence_layout_version == Some(2)
    }

    pub fn active_story(&self) -> Option<&Story> {
        self.active_goal_id.as_deref().and_then(|id| self.story(id))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AggregateCompletion {
    pub status: String,
    #[serde(default)]
    pub completed_at: String,
    #[serde(default)]
    pub evidence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_goal: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidationBatch {
    pub batch_id: String,
    pub member_ids: Vec<String>,
    pub final_goal_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Story {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub success_criteria: Vec<Criterion>,
    #[serde(default)]
    pub attempt: u64,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_blocked_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering_status: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub superseded_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supersedes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_occurrence_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_external_decision: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub non_retriable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering_evidence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering_rationale: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Story {
    pub fn criterion(&self, id: &str) -> Option<&Criterion> {
        self.success_criteria
            .iter()
            .find(|criterion| criterion.id == id)
    }

    pub fn is_superseded(&self) -> bool {
        self.steering_status.as_deref() == Some("superseded")
    }

    pub fn is_steering_blocked(&self) -> bool {
        self.steering_status.as_deref() == Some("blocked")
    }

    /// Clears blocker and failure bookkeeping (start and complete do this).
    pub fn clear_blocker_fields(&mut self) {
        self.failed_at = None;
        self.failure_reason = None;
        self.blocked_reason = None;
        self.blocker_signature = None;
        self.blocker_occurrence_count = None;
        self.required_external_decision = None;
        self.non_retriable = false;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Criterion {
    pub id: String,
    #[serde(default)]
    pub scenario: String,
    #[serde(default)]
    pub user_model: String,
    #[serde(default)]
    pub expected_evidence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub essential: Option<bool>,
    #[serde(default)]
    pub captured_evidence: Option<String>,
    #[serde(default)]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<Vec<Value>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Criterion {
    pub fn is_pass(&self) -> bool {
        self.status == "pass"
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerEntry {
    pub at: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criterion_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criterion_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_goal: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_evidence: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_gate: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mutation_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_occurrence_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_external_decision: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl LedgerEntry {
    pub fn new(kind: &str, at: &str) -> Self {
        Self {
            at: at.to_owned(),
            kind: kind.to_owned(),
            ..Self::default()
        }
    }

    pub fn goal(mut self, goal_id: &str) -> Self {
        self.goal_id = Some(goal_id.to_owned());
        self
    }

    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    pub fn status(mut self, status: &str) -> Self {
        self.status = Some(status.to_owned());
        self
    }

    /// Numeric suffix of `<revision>-<sequence>` / `legacy-<line>`, used for ordering.
    pub fn sequence(&self) -> u64 {
        self.id
            .as_deref()
            .and_then(|id| id.rsplit('-').next())
            .and_then(|tail| tail.parse().ok())
            .unwrap_or(0)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RevisionRecord {
    pub version: u64,
    pub revision: u64,
    pub plan: Plan,
    #[serde(default)]
    pub ledger: Vec<LedgerEntry>,
}

/// Current time as RFC 3339 UTC with milliseconds and `Z`.
pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Serializes an on-disk document; the failure is reported with its stable code.
pub fn to_json<T: Serialize>(value: &T) -> UlwResult<Value> {
    serde_json::to_value(value).map_err(|error| UlwError::serialize(&error))
}
