//! The text an agent receives when a story starts, and the runnable next actions the other
//! subcommands print. Every embedded command has the form `mhc ulw-loop <sub> --session-id <sid>`.

use crate::model::{Criterion, Plan, Story};
use crate::rules;
use serde_json::{Value, json};

/// `mhc ulw-loop <subcommand> --session-id <sid> <rest>`.
pub fn command(sid: &str, subcommand: &str, rest: &str) -> String {
    if rest.is_empty() {
        format!("mhc ulw-loop {subcommand} --session-id {sid}")
    } else {
        format!("mhc ulw-loop {subcommand} --session-id {sid} {rest}")
    }
}

/// What `complete-goals` hands the agent for one active story.
#[derive(Debug, Clone, PartialEq)]
pub struct Instruction {
    pub text: String,
    /// The driver objective that must be passed to `create_goal` verbatim.
    pub objective: String,
}

impl Instruction {
    pub fn to_json(&self) -> Value {
        json!({ "text": self.text, "json": { "objective": self.objective } })
    }
}

fn criterion_line(criterion: &Criterion) -> String {
    let weight = if criterion.essential == Some(false) {
        "non-essential"
    } else {
        "essential"
    };
    let progress = if criterion.is_pass() {
        criterion.status.clone()
    } else {
        format!("{} (remaining work)", criterion.status)
    };
    format!(
        "- {} [{weight}] ({}) scenario: {} | expected evidence: {} | status: {progress}",
        criterion.id, criterion.user_model, criterion.scenario, criterion.expected_evidence
    )
}

/// The instruction for starting or resuming `story`.
pub fn instruction(plan: &Plan, story: &Story, sid: &str) -> Instruction {
    let objective = rules::expected_objective(plan, Some(story));
    let aggregate = plan.is_aggregate();
    let final_candidate = rules::is_final_candidate(plan, &story.id);
    let mut lines: Vec<String> = vec![
        format!(
            "ULW-LOOP {} - story {}: {}",
            if aggregate { "AGGREGATE" } else { "PER-STORY" },
            story.id,
            story.title
        ),
        format!("mode: {}", plan.mode_name()),
        format!("plan: {}", plan.goals_path),
        format!("ledger: {}", plan.ledger_path),
        String::new(),
        format!("active story: {} - {}", story.id, story.title),
        format!("objective: {}", story.objective),
        String::new(),
        "success criteria:".to_owned(),
    ];
    lines.extend(story.success_criteria.iter().map(criterion_line));
    lines.push(String::new());
    lines.push("driver goal rules:".to_owned());
    lines.push(
        "- create_goal accepts the objective only; goals carry no numeric limits.".to_owned(),
    );
    lines
        .push("- Call get_goal first and call create_goal only when no goal is active.".to_owned());
    if aggregate {
        lines.push(
            "- If the active goal already holds this plan's aggregate objective, keep working under it."
                .to_owned(),
        );
    }
    lines.push(
        "- If a different goal is active, finish or checkpoint that work before starting this one."
            .to_owned(),
    );
    if aggregate && !final_candidate {
        lines.push(format!(
            "- {} is not the final story: do not call update_goal for it. Record its checkpoint instead:",
            story.id
        ));
        lines.push(format!(
            "    {}",
            command(
                sid,
                "checkpoint",
                &format!(
                    "--goal-id {} --status complete --evidence \"<what proves it>\"",
                    story.id
                )
            )
        ));
    } else if final_candidate {
        lines.push(
            "- This is the final story: call update_goal with status complete only after the quality gate below passes."
                .to_owned(),
        );
    } else {
        lines.push(
            "- Call update_goal with status complete once every criterion passes and the checkpoint is recorded."
                .to_owned(),
        );
    }
    lines.push(format!(
        "- Record each criterion result with: {}",
        command(
            sid,
            "record-evidence",
            &format!(
                "--goal-id {} --criterion-id <id> --status pass|fail|blocked --evidence \"<proof>\"",
                story.id
            )
        )
    ));
    lines.push(String::new());
    if plan.layout_v2() {
        let attempt_dir = rules::attempt_dir(sid, story);
        lines.push(format!(
            "evidence for this attempt goes under {attempt_dir}/ - the final checkpoint rejects artifacts outside that directory."
        ));
    } else {
        lines.push("evidence artifacts for this plan live under .omo/evidence/.".to_owned());
    }
    if final_candidate {
        lines.push(String::new());
        lines.push("quality gate (this is the final candidate):".to_owned());
        lines.push(
            "1. Run the manual QA yourself; the gate records it as manualQa.by = main-session."
                .to_owned(),
        );
        lines.push(
            "2. Start exactly one gate reviewer through the task tool with category deep-high; if that model is unavailable fall back to deep-low, then unspecified-high, then unspecified-low."
                .to_owned(),
        );
        lines.push(
            "   Record the reviewer as gateReview.by = category:<name> for the category that actually ran."
                .to_owned(),
        );
        lines.push(format!(
            "3. Build the gate document: {}",
            command(
                sid,
                "checkpoint",
                &format!("--goal-id {} --print-template --json", story.id)
            )
        ));
        lines.push(
            "   Replace every placeholder with real content and point at real, non-empty artifacts."
                .to_owned(),
        );
        lines.push(format!(
            "4. Call update_goal with status complete, read the goal again with get_goal, then run: {}",
            command(
                sid,
                "checkpoint",
                &format!(
                    "--goal-id {} --status complete --evidence \"<summary>\" --codex-goal-json '<get_goal output>' --quality-gate-json <gate.json>",
                    story.id
                )
            )
        ));
        lines.push(format!(
            "5. If the review is not clean, do not complete: record the blockers with {}",
            command(
                sid,
                "record-review-blockers",
                &format!(
                    "--goal-id {} --title \"<blocker story>\" --objective \"<what to fix>\" --evidence \"<review findings>\" --codex-goal-json '<get_goal output>'",
                    story.id
                )
            )
        ));
    }
    lines.push(String::new());
    lines.push(format!(
        "if the story cannot be completed: {} and then {}",
        command(
            sid,
            "checkpoint",
            &format!(
                "--goal-id {} --status failed --evidence \"<why>\"",
                story.id
            )
        ),
        command(sid, "complete-goals", "--retry-failed")
    ));
    lines.push(String::new());
    lines.push("create_goal payload:".to_owned());
    lines.push(format!("{:#}", json!({ "objective": objective })));
    Instruction {
        text: lines.join("\n"),
        objective,
    }
}

/// Why a run has nothing left to start and cannot continue by itself.
pub fn handoff(story: &Story) -> String {
    format!(
        "{} ({}) needs a decision that only the user can make: {}. Do not retry it until that external state changes.",
        story.id,
        story.title,
        story
            .required_external_decision
            .as_deref()
            .unwrap_or("an external decision")
    )
}

/// The line `complete-goals` prints when nothing can be started; unresolved stories are named
/// instead of claiming completion.
pub fn done_line(plan: &Plan) -> String {
    let unresolved: Vec<&str> = plan
        .goals
        .iter()
        .filter(|story| !rules::is_resolved(plan, story))
        .map(|story| story.id.as_str())
        .collect();
    if unresolved.is_empty() {
        "ulw-loop: no goals left to start; every story is resolved.".to_owned()
    } else {
        format!(
            "ulw-loop: no goals left to start, but these stories are not resolved: {}.",
            unresolved.join(", ")
        )
    }
}

/// Next actions of `status`: runnable commands for whatever comes next.
pub fn status_actions(plan: &Plan, sid: &str) -> Vec<String> {
    let mut actions: Vec<String> = Vec::new();
    if plan.goals.is_empty() {
        actions.push(format!(
            "No stories yet: bootstrap the plan with `{}`.",
            command(sid, "create-goals", "--brief \"<brief>\" --json")
        ));
        return actions;
    }
    if let Some(story) = plan.active_story() {
        let open: Vec<&str> = story
            .success_criteria
            .iter()
            .filter(|criterion| !criterion.is_pass())
            .map(|criterion| criterion.id.as_str())
            .collect();
        if !open.is_empty() {
            actions.push(format!(
                "{} has {} criteria that do not pass yet ({}): record each result with `{}`.",
                story.id,
                open.len(),
                open.join(", "),
                command(
                    sid,
                    "record-evidence",
                    &format!(
                        "--goal-id {} --criterion-id <id> --status pass --evidence \"<proof>\" --json",
                        story.id
                    )
                )
            ));
        } else if rules::is_final_candidate(plan, &story.id) {
            actions.push(format!(
                "{} is the final story and every criterion passes: complete the driver goal with update_goal once the quality gate is ready. Build the gate with `{}` and put its artifacts in {}.",
                story.id,
                command(
                    sid,
                    "checkpoint",
                    &format!("--goal-id {} --print-template --json", story.id)
                ),
                rules::attempt_dir(sid, story)
            ));
        } else {
            actions.push(format!(
                "{} passes every criterion: close it with `{}`.",
                story.id,
                command(
                    sid,
                    "checkpoint",
                    &format!(
                        "--goal-id {} --status complete --evidence \"<summary>\" --json",
                        story.id
                    )
                )
            ));
        }
    } else if rules::is_done(plan) {
        actions.push("The run is complete: there is nothing left to start.".to_owned());
    } else if plan
        .goals
        .iter()
        .any(|story| story.status == "pending" && rules::is_schedulable(story))
    {
        actions.push(format!(
            "No story is active: start the next one with `{}`.",
            command(sid, "complete-goals", "--json")
        ));
    }
    for story in &plan.goals {
        if story.status == "review_blocked" && story.superseded_by.is_empty() {
            actions.push(format!(
                "{} is review_blocked without a blocker story: record one with `{}`.",
                story.id,
                command(
                    sid,
                    "record-review-blockers",
                    &format!(
                        "--goal-id {} --title \"<blocker story>\" --objective \"<what to fix>\" --evidence \"<review findings>\" --codex-goal-json '<get_goal output>'",
                        story.id
                    )
                )
            ));
        }
    }
    if !plan.layout_v2() {
        actions.push("Evidence artifacts for this plan go under .omo/evidence/.".to_owned());
    }
    actions
}
