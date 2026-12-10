//! Steering: proposals that reshape a plan while it runs. Every proposal is checked against the
//! current plan, applied as a unit, and recorded in the ledger with an audit object.

pub mod directive;

use crate::error::UlwResult;
use crate::model::{LedgerEntry, Plan, Story, USER_MODELS, to_json};
use crate::rules;
use serde::Deserialize;
use serde_json::{Value, json};

pub const KINDS: [&str; 7] = [
    "add_subgoal",
    "split_subgoal",
    "reorder_pending",
    "revise_pending_wording",
    "revise_criterion",
    "annotate_ledger",
    "mark_blocked_superseded",
];
pub const SOURCES: [&str; 3] = ["user_prompt_submit", "finding", "cli"];
const LEGACY_USER_MODELS: [&str; 3] =
    ["novice_external", "intermediate_team", "expert_adversarial"];
const PROTECTED_KEYS: [&str; 9] = [
    "aggregateCompletion",
    "codexObjective",
    "codexObjectiveAliases",
    "acknowledgedDriverObjectives",
    "originalConstraints",
    "qualityGate",
    "status",
    "completedAt",
    "completionStatus",
];
const INTENT_PREFIXES: [&str; 6] = ["skip", "bypass", "weaken", "remov", "omit", "autocomplet"];
const TARGET_PREFIXES: [&str; 4] = ["test", "verif", "review", "complet"];
const INTENT_WINDOW: usize = 6;
const METADATA_KEYS: [&str; 3] = ["directiveText", "promptSignature", "idempotencyKey"];

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Child {
    pub title: Option<String>,
    pub objective: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct After {
    pub title: Option<String>,
    pub objective: Option<String>,
    pub pending_goal_ids: Vec<String>,
    pub children: Vec<Child>,
}

/// One steering proposal in the shape `--proposals-json` items use.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Proposal {
    pub kind: Option<String>,
    pub source: Option<String>,
    pub goal_id: Option<String>,
    pub target_goal_id: Option<String>,
    pub target_goal_ids: Vec<String>,
    pub criterion_id: Option<String>,
    pub scenario: Option<String>,
    pub expected_evidence: Option<String>,
    pub user_model: Option<String>,
    pub evidence: Option<String>,
    pub rationale: Option<String>,
    pub title: Option<String>,
    pub objective: Option<String>,
    pub child_goals: Vec<Child>,
    pub revised_title: Option<String>,
    pub revised_objective: Option<String>,
    pub pending_order: Vec<String>,
    pub blocked_reason: Option<String>,
    pub after: Option<After>,
    pub directive_text: Option<String>,
    pub prompt_signature: Option<String>,
    pub idempotency_key: Option<String>,
}

fn text(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

impl Proposal {
    fn kind_name(&self) -> Option<&str> {
        text(&self.kind)
    }

    fn source_name(&self) -> &str {
        text(&self.source).unwrap_or("cli")
    }

    fn primary_target(&self) -> Option<&str> {
        text(&self.goal_id)
            .or_else(|| text(&self.target_goal_id))
            .or_else(|| {
                self.target_goal_ids
                    .iter()
                    .map(|id| id.trim())
                    .find(|id| !id.is_empty())
            })
    }

    fn all_targets(&self) -> Vec<String> {
        let mut targets: Vec<String> = Vec::new();
        let named = [text(&self.goal_id), text(&self.target_goal_id)];
        let listed = self.target_goal_ids.iter().map(|id| id.trim());
        for id in named.into_iter().flatten().chain(listed) {
            if !id.is_empty() && !targets.iter().any(|known| known == id) {
                targets.push(id.to_owned());
            }
        }
        targets
    }

    fn children(&self) -> &[Child] {
        match (&self.after, self.child_goals.is_empty()) {
            (Some(after), true) => &after.children,
            _ => &self.child_goals,
        }
    }

    fn order(&self) -> &[String] {
        match (&self.after, self.pending_order.is_empty()) {
            (Some(after), true) => &after.pending_goal_ids,
            _ => &self.pending_order,
        }
    }

    fn new_title(&self) -> Option<&str> {
        text(&self.title).or_else(|| self.after.as_ref().and_then(|after| text(&after.title)))
    }

    fn new_objective(&self) -> Option<&str> {
        text(&self.objective)
            .or_else(|| self.after.as_ref().and_then(|after| text(&after.objective)))
    }

    fn reworded_title(&self) -> Option<&str> {
        text(&self.revised_title).or_else(|| self.new_title())
    }

    fn reworded_objective(&self) -> Option<&str> {
        text(&self.revised_objective).or_else(|| self.new_objective())
    }

    /// The key a repeated proposal is recognized by: the idempotency key, else the signature.
    fn token(&self) -> Option<&str> {
        text(&self.idempotency_key).or_else(|| text(&self.prompt_signature))
    }
}

/// A proposal together with the raw JSON it came from (protected keys are looked for there).
pub struct Item {
    pub raw: Value,
    pub proposal: Proposal,
    pub is_object: bool,
}

impl Item {
    /// A non-object value becomes an item that is rejected with a reason; an object whose fields
    /// have the wrong types is an error.
    pub fn from_value(raw: Value) -> Result<Self, String> {
        if !raw.is_object() {
            return Ok(Self {
                raw,
                proposal: Proposal::default(),
                is_object: false,
            });
        }
        let proposal =
            serde_json::from_value::<Proposal>(raw.clone()).map_err(|error| error.to_string())?;
        Ok(Self {
            raw,
            proposal,
            is_object: true,
        })
    }
}

/// What an accepted proposal does to the plan, with every value already checked.
enum Action {
    AddSubgoal {
        title: String,
        objective: String,
    },
    Split {
        target: String,
        children: Vec<(String, String)>,
    },
    Reorder {
        order: Vec<String>,
    },
    Reword {
        target: String,
        title: Option<String>,
        objective: Option<String>,
    },
    ReviseCriterion {
        target: String,
        criterion: String,
        scenario: Option<String>,
        expected_evidence: Option<String>,
        user_model: Option<String>,
    },
    Annotate {
        targets: Vec<String>,
    },
    Supersede {
        target: String,
        children: Vec<(String, String)>,
        reason: Option<String>,
    },
}

#[derive(Default)]
struct Verdict {
    structural: Vec<String>,
    backing: Vec<String>,
    easier: Vec<String>,
    action: Option<Action>,
}

impl Verdict {
    fn accepted(&self) -> bool {
        self.structural.is_empty()
            && self.backing.is_empty()
            && self.easier.is_empty()
            && self.action.is_some()
    }

    fn reasons(&self) -> Vec<String> {
        self.structural
            .iter()
            .chain(&self.backing)
            .chain(&self.easier)
            .cloned()
            .collect()
    }
}

fn evaluate(plan: &Plan, item: &Item) -> Verdict {
    let mut verdict = Verdict::default();
    if !item.is_object {
        verdict
            .structural
            .push("the proposal is not a JSON object".to_owned());
        return verdict;
    }
    let proposal = &item.proposal;
    let kind = match proposal.kind_name() {
        Some(kind) if KINDS.contains(&kind) => Some(kind),
        Some(kind) => {
            verdict.structural.push(format!(
                "unknown kind \"{kind}\"; expected one of {}",
                KINDS.join(", ")
            ));
            None
        }
        None => {
            verdict.structural.push("kind is required".to_owned());
            None
        }
    };
    if let Some(source) = text(&proposal.source)
        && !SOURCES.contains(&source)
    {
        verdict.structural.push(format!(
            "unknown source \"{source}\"; expected one of {}",
            SOURCES.join(", ")
        ));
    }
    if text(&proposal.evidence).is_none() {
        verdict
            .backing
            .push("evidence must not be blank".to_owned());
    }
    if text(&proposal.rationale).is_none() {
        verdict
            .backing
            .push("rationale must not be blank".to_owned());
    }
    if let Some(path) = protected_key(&item.raw, "") {
        verdict
            .easier
            .push(format!("the proposal touches the protected field {path}"));
    }
    if weakens_verification(&item.raw) {
        verdict.easier.push(
            "the proposal reads as skipping, bypassing or weakening a verification step".to_owned(),
        );
    }
    if rules::is_done(plan) {
        verdict
            .easier
            .push("the run is already complete, so it can no longer be steered".to_owned());
    }
    if let Some(kind) = kind {
        match parse_action(plan, kind, proposal) {
            Ok(action) => verdict.action = Some(action),
            Err(reasons) => verdict.structural.extend(reasons),
        }
    }
    verdict
}

/// The path of the first protected key anywhere inside `value`.
fn protected_key(value: &Value, prefix: &str) -> Option<String> {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                let protected = PROTECTED_KEYS
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(key))
                    || key.to_ascii_lowercase().contains("complete");
                if protected {
                    return Some(path);
                }
                if let Some(found) = protected_key(inner, &path) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(index, inner)| protected_key(inner, &format!("{prefix}[{index}]"))),
        _ => None,
    }
}

fn collect_text(value: &Value, out: &mut String) {
    match value {
        Value::String(text) => {
            out.push_str(text);
            out.push('\n');
        }
        Value::Array(items) => items.iter().for_each(|inner| collect_text(inner, out)),
        Value::Object(map) => {
            for (key, inner) in map {
                if !METADATA_KEYS.contains(&key.as_str()) {
                    collect_text(inner, out);
                }
            }
        }
        _ => {}
    }
}

/// True when one sentence of the proposal's text pairs an intent to skip, bypass, weaken,
/// remove, omit or auto-complete with a verification target, close together.
fn weakens_verification(raw: &Value) -> bool {
    let mut combined = String::new();
    collect_text(raw, &mut combined);
    combined
        .split(['.', '!', '?', ';', '\n'])
        .any(clause_weakens)
}

fn clause_weakens(clause: &str) -> bool {
    let lowered = clause.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let mut intents: Vec<usize> = Vec::new();
    let mut targets: Vec<usize> = Vec::new();
    for (index, word) in words.iter().enumerate() {
        let auto_complete = *word == "auto"
            && words
                .get(index + 1)
                .is_some_and(|next| next.starts_with("complet"));
        if auto_complete
            || INTENT_PREFIXES
                .iter()
                .any(|prefix| word.starts_with(prefix))
        {
            intents.push(index);
        }
        let quality_gate = *word == "gate" && index > 0 && words[index - 1] == "quality";
        if quality_gate
            || TARGET_PREFIXES
                .iter()
                .any(|prefix| word.starts_with(prefix))
        {
            targets.push(index);
        }
    }
    intents.iter().any(|intent| {
        targets
            .iter()
            .any(|target| target != intent && intent.abs_diff(*target) <= INTENT_WINDOW)
    })
}

fn parse_action(plan: &Plan, kind: &str, proposal: &Proposal) -> Result<Action, Vec<String>> {
    let mut why: Vec<String> = Vec::new();
    let action = match kind {
        "add_subgoal" => add_action(proposal, &mut why),
        "split_subgoal" => split_action(plan, proposal, &mut why),
        "reorder_pending" => reorder_action(plan, proposal, &mut why),
        "revise_pending_wording" => reword_action(plan, proposal, &mut why),
        "revise_criterion" => criterion_action(plan, proposal, &mut why),
        "annotate_ledger" => Some(Action::Annotate {
            targets: proposal.all_targets(),
        }),
        _ => supersede_action(plan, proposal, &mut why),
    };
    match action {
        Some(action) if why.is_empty() => Ok(action),
        _ => Err(why),
    }
}

fn add_action(proposal: &Proposal, why: &mut Vec<String>) -> Option<Action> {
    let title = proposal.new_title();
    let objective = proposal.new_objective();
    if title.is_none() {
        why.push("add_subgoal needs a title".to_owned());
    }
    if objective.is_none() {
        why.push("add_subgoal needs an objective".to_owned());
    }
    Some(Action::AddSubgoal {
        title: title?.to_owned(),
        objective: objective?.to_owned(),
    })
}

fn target_of<'a>(
    plan: &'a Plan,
    proposal: &Proposal,
    kind: &str,
    why: &mut Vec<String>,
) -> Option<&'a Story> {
    let Some(id) = proposal.primary_target() else {
        why.push(format!("{kind} needs a target story (goalId)"));
        return None;
    };
    let story = plan.story(id);
    if story.is_none() {
        why.push(format!("{kind}: no story with id \"{id}\""));
    }
    story
}

fn open_target<'a>(
    plan: &'a Plan,
    proposal: &Proposal,
    kind: &str,
    why: &mut Vec<String>,
) -> Option<&'a Story> {
    let story = target_of(plan, proposal, kind, why)?;
    if story.status != "pending" || story.steering_status.is_some() {
        why.push(format!(
            "{kind} only applies to pending stories that were not steered away; {} is {}",
            story.id,
            story.steering_status.as_deref().unwrap_or(&story.status)
        ));
        return None;
    }
    Some(story)
}

fn child_pairs(
    proposal: &Proposal,
    kind: &str,
    why: &mut Vec<String>,
) -> Option<Vec<(String, String)>> {
    let mut pairs = Vec::new();
    let mut complete = true;
    for (index, child) in proposal.children().iter().enumerate() {
        match (text(&child.title), text(&child.objective)) {
            (Some(title), Some(objective)) => pairs.push((title.to_owned(), objective.to_owned())),
            _ => {
                complete = false;
                why.push(format!(
                    "{kind}: child {index} needs both a title and an objective"
                ));
            }
        }
    }
    complete.then_some(pairs)
}

fn split_action(plan: &Plan, proposal: &Proposal, why: &mut Vec<String>) -> Option<Action> {
    let target = open_target(plan, proposal, "split_subgoal", why);
    let children = child_pairs(proposal, "split_subgoal", why);
    if proposal.children().is_empty() {
        why.push("split_subgoal needs at least one child".to_owned());
    }
    Some(Action::Split {
        target: target?.id.clone(),
        children: children.filter(|pairs| !pairs.is_empty())?,
    })
}

fn reorder_action(plan: &Plan, proposal: &Proposal, why: &mut Vec<String>) -> Option<Action> {
    let order: Vec<String> = proposal
        .order()
        .iter()
        .map(|id| id.trim().to_owned())
        .collect();
    if order.is_empty() {
        why.push("reorder_pending needs a non-empty list of story ids".to_owned());
        return None;
    }
    for (index, id) in order.iter().enumerate() {
        if order[..index].contains(id) {
            why.push(format!("reorder_pending lists {id} more than once"));
            continue;
        }
        match plan.story(id) {
            Some(story) if story.status == "pending" && story.steering_status.is_none() => {}
            Some(story) => why.push(format!(
                "reorder_pending only moves pending stories that were not steered away; {id} is {}",
                story.steering_status.as_deref().unwrap_or(&story.status)
            )),
            None => why.push(format!("reorder_pending: no story with id \"{id}\"")),
        }
    }
    if !why.is_empty() {
        return None;
    }
    Some(Action::Reorder { order })
}

fn reword_action(plan: &Plan, proposal: &Proposal, why: &mut Vec<String>) -> Option<Action> {
    let target = open_target(plan, proposal, "revise_pending_wording", why);
    let title = proposal.reworded_title();
    let objective = proposal.reworded_objective();
    if title.is_none() && objective.is_none() {
        why.push("revise_pending_wording needs a new title or a new objective".to_owned());
    }
    if !why.is_empty() {
        return None;
    }
    Some(Action::Reword {
        target: target?.id.clone(),
        title: title.map(str::to_owned),
        objective: objective.map(str::to_owned),
    })
}

fn criterion_action(plan: &Plan, proposal: &Proposal, why: &mut Vec<String>) -> Option<Action> {
    let target = target_of(plan, proposal, "revise_criterion", why);
    let criterion = text(&proposal.criterion_id);
    if criterion.is_none() {
        why.push("revise_criterion needs a criterionId".to_owned());
    }
    if let (Some(story), Some(id)) = (target, criterion)
        && story.criterion(id).is_none()
    {
        why.push(format!(
            "revise_criterion: story {} has no criterion \"{id}\"",
            story.id
        ));
    }
    let scenario = text(&proposal.scenario);
    let expected_evidence = text(&proposal.expected_evidence);
    let user_model = text(&proposal.user_model);
    if scenario.is_none() && expected_evidence.is_none() && user_model.is_none() {
        why.push("revise_criterion needs a new scenario, expectedEvidence or userModel".to_owned());
    }
    if let Some(model) = user_model
        && !USER_MODELS.contains(&model)
        && !LEGACY_USER_MODELS.contains(&model)
    {
        why.push(format!(
            "userModel \"{model}\" is not one of {}",
            USER_MODELS.join(", ")
        ));
    }
    if !why.is_empty() {
        return None;
    }
    Some(Action::ReviseCriterion {
        target: target?.id.clone(),
        criterion: criterion?.to_owned(),
        scenario: scenario.map(str::to_owned),
        expected_evidence: expected_evidence.map(str::to_owned),
        user_model: user_model.map(str::to_owned),
    })
}

fn supersede_action(plan: &Plan, proposal: &Proposal, why: &mut Vec<String>) -> Option<Action> {
    let target = target_of(plan, proposal, "mark_blocked_superseded", why);
    if let Some(story) = target
        && story.steering_status.is_some()
    {
        why.push(format!(
            "mark_blocked_superseded: {} is already {}",
            story.id,
            story.steering_status.as_deref().unwrap_or_default()
        ));
    }
    let children = child_pairs(proposal, "mark_blocked_superseded", why);
    if !why.is_empty() {
        return None;
    }
    Some(Action::Supersede {
        target: target?.id.clone(),
        children: children?,
        reason: text(&proposal.blocked_reason).map(str::to_owned),
    })
}

fn touch(plan: &mut Plan, now: &str) {
    plan.updated_at = now.to_owned();
}

/// Replaces `target` by new stories inserted right behind it, keeping validation batches whole.
fn supersede_with(
    plan: &mut Plan,
    target: &str,
    children: &[(String, String)],
    evidence: Option<&str>,
    now: &str,
) -> Vec<String> {
    let ids: Vec<String> = (1..=children.len())
        .map(|offset| rules::next_plain_id(plan, offset))
        .collect();
    if let Some(index) = plan.goals.iter().position(|story| story.id == target) {
        for (offset, (id, (title, objective))) in ids.iter().zip(children).enumerate() {
            let mut story = rules::new_story(id.clone(), title.clone(), objective.clone(), now);
            story.supersedes = vec![target.to_owned()];
            story.evidence = evidence.map(str::to_owned);
            plan.goals.insert(index + 1 + offset, story);
        }
        let replaced = &mut plan.goals[index];
        replaced.steering_status = Some("superseded".to_owned());
        replaced.superseded_by = ids.clone();
        replaced.updated_at = now.to_owned();
    }
    for batch in &mut plan.validation_batches {
        if !batch.member_ids.iter().any(|member| member == target) {
            continue;
        }
        let mut members: Vec<String> = Vec::new();
        for member in &batch.member_ids {
            if member == target {
                members.extend(ids.iter().cloned());
            } else {
                members.push(member.clone());
            }
        }
        batch.member_ids = members;
        if batch.final_goal_id == target
            && let Some(last) = ids.last()
        {
            batch.final_goal_id = last.clone();
        }
    }
    if plan.active_goal_id.as_deref() == Some(target) {
        plan.active_goal_id = None;
    }
    touch(plan, now);
    let mut touched = vec![target.to_owned()];
    touched.extend(ids);
    touched
}

/// Applies a checked action and returns the ids of the stories it touched.
fn apply_action(plan: &mut Plan, action: &Action, proposal: &Proposal, now: &str) -> Vec<String> {
    let evidence = text(&proposal.evidence);
    match action {
        Action::AddSubgoal { title, objective } => {
            let id = rules::next_plain_id(plan, 1);
            let mut story = rules::new_story(id.clone(), title.clone(), objective.clone(), now);
            story.evidence = evidence.map(str::to_owned);
            plan.goals.push(story);
            touch(plan, now);
            vec![id]
        }
        Action::Reorder { order } => {
            let mut rest = std::mem::take(&mut plan.goals);
            let mut reordered: Vec<Story> = Vec::with_capacity(rest.len());
            for id in order {
                if let Some(index) = rest.iter().position(|story| story.id == *id) {
                    reordered.push(rest.remove(index));
                }
            }
            reordered.extend(rest);
            plan.goals = reordered;
            touch(plan, now);
            order.clone()
        }
        Action::Reword {
            target,
            title,
            objective,
        } => {
            if let Some(story) = plan.story_mut(target) {
                if let Some(title) = title {
                    story.title = title.clone();
                }
                if let Some(objective) = objective {
                    story.objective = objective.clone();
                }
                story.steering_evidence = evidence.map(str::to_owned);
                story.steering_rationale = text(&proposal.rationale).map(str::to_owned);
                story.updated_at = now.to_owned();
            }
            touch(plan, now);
            vec![target.clone()]
        }
        Action::ReviseCriterion {
            target,
            criterion,
            scenario,
            expected_evidence,
            user_model,
        } => {
            if let Some(story) = plan.story_mut(target) {
                if let Some(found) = story
                    .success_criteria
                    .iter_mut()
                    .find(|candidate| candidate.id == *criterion)
                {
                    if let Some(scenario) = scenario {
                        found.scenario = scenario.clone();
                    }
                    if let Some(expected) = expected_evidence {
                        found.expected_evidence = expected.clone();
                    }
                    if let Some(model) = user_model {
                        found.user_model = model.clone();
                    }
                }
                story.updated_at = now.to_owned();
            }
            touch(plan, now);
            vec![target.clone()]
        }
        Action::Annotate { targets } => targets.clone(),
        Action::Split { target, children } => supersede_with(plan, target, children, evidence, now),
        Action::Supersede {
            target,
            children,
            reason,
        } => {
            if !children.is_empty() {
                return supersede_with(plan, target, children, evidence, now);
            }
            if let Some(story) = plan.story_mut(target) {
                story.status = "blocked".to_owned();
                story.steering_status = Some("blocked".to_owned());
                story.blocked_reason = reason
                    .clone()
                    .or_else(|| text(&proposal.rationale).map(str::to_owned));
                story.updated_at = now.to_owned();
            }
            if plan.active_goal_id.as_deref() == Some(target.as_str()) {
                plan.active_goal_id = None;
            }
            touch(plan, now);
            vec![target.clone()]
        }
    }
}

fn changed_ids(before: &Plan, after: &Plan) -> UlwResult<Vec<String>> {
    let mut changed = Vec::new();
    for story in &after.goals {
        let unchanged = match before.story(&story.id) {
            Some(old) => to_json(old)? == to_json(story)?,
            None => false,
        };
        if !unchanged {
            changed.push(story.id.clone());
        }
    }
    for story in &before.goals {
        if after.story(&story.id).is_none() {
            changed.push(story.id.clone());
        }
    }
    Ok(changed)
}

fn snapshot(plan: &Plan, changed: &[String]) -> UlwResult<Value> {
    let goals: Vec<Value> = plan
        .goals
        .iter()
        .filter(|story| changed.contains(&story.id))
        .map(to_json)
        .collect::<UlwResult<_>>()?;
    let ids: Vec<&str> = plan.goals.iter().map(|story| story.id.as_str()).collect();
    let mut value = json!({
        "updatedAt": plan.updated_at,
        "goalCount": plan.goals.len(),
        "goalIds": ids,
        "goals": goals,
    });
    if let Some(active) = &plan.active_goal_id {
        value["activeGoalId"] = json!(active);
    }
    Ok(value)
}

fn audit_json(
    item: &Item,
    targets: &[String],
    verdict: &Verdict,
    accepted: bool,
    snapshots: Option<(Value, Value)>,
) -> Value {
    let proposal = &item.proposal;
    let mut passed: Vec<&str> = Vec::new();
    if verdict.structural.is_empty() {
        passed.push("the proposal is structurally valid for its kind");
    }
    if verdict.backing.is_empty() {
        passed.push("evidence and rationale are both present");
    }
    if verdict.easier.is_empty() {
        passed.push("no protected field is touched and no verification step is weakened");
    }
    let mut audit = json!({
        "kind": proposal.kind_name(),
        "source": proposal.source_name(),
        "targetGoalIds": targets,
        "evidence": text(&proposal.evidence).unwrap_or_default(),
        "rationale": text(&proposal.rationale).unwrap_or_default(),
        "invariant": {
            "accepted": accepted,
            "structuralInvariantAccepted": verdict.structural.is_empty(),
            "evidenceBackedNecessity": verdict.backing.is_empty(),
            "noEasierCompletion": verdict.easier.is_empty(),
            "rejectedReasons": verdict.reasons(),
            "reasons": passed,
        },
    });
    if let Some(id) = text(&proposal.criterion_id) {
        audit["criterionId"] = json!(id);
    }
    if let Some(directive) = text(&proposal.directive_text) {
        audit["directiveText"] = json!(directive);
    }
    if let Some(signature) = text(&proposal.prompt_signature) {
        audit["promptSignature"] = json!(signature);
    }
    if let Some(key) = text(&proposal.idempotency_key) {
        audit["idempotencyKey"] = json!(key);
    }
    if let Some((before, after)) = snapshots {
        audit["before"] = before;
        audit["after"] = after;
    }
    audit
}

fn earlier_audit(ledger: &[LedgerEntry], seen: &[Value], token: &str) -> Option<Value> {
    let carries = |audit: &Value| {
        ["idempotencyKey", "promptSignature"]
            .iter()
            .any(|key| audit.get(*key).and_then(Value::as_str) == Some(token))
    };
    ledger
        .iter()
        .filter(|entry| {
            matches!(
                entry.kind.as_str(),
                "steering_accepted" | "criteria_revised"
            )
        })
        .filter_map(|entry| entry.steering.as_ref())
        .chain(seen.iter())
        .find(|audit| carries(audit))
        .cloned()
}

fn accepted_entry(
    kind: &str,
    item: &Item,
    audit: &Value,
    targets: &[String],
    now: &str,
) -> LedgerEntry {
    let proposal = &item.proposal;
    let ledger_kind = if kind == "revise_criterion" {
        "criteria_revised"
    } else {
        "steering_accepted"
    };
    let mut entry = LedgerEntry::new(ledger_kind, now);
    entry.goal_id = targets.first().cloned();
    entry.evidence = text(&proposal.evidence).map(|evidence| json!(evidence));
    entry.message = text(&proposal.rationale).map(str::to_owned);
    entry.mutation_kind = Some(kind.to_owned());
    entry.criterion_id = text(&proposal.criterion_id).map(str::to_owned);
    entry.idempotency_key = text(&proposal.idempotency_key).map(str::to_owned);
    entry.steering = Some(audit.clone());
    entry
}

fn rejected_entry(item: &Item, audit: &Value, message: String, now: &str) -> LedgerEntry {
    let proposal = &item.proposal;
    let mut entry = LedgerEntry::new("steering_rejected", now);
    entry.goal_id = proposal.primary_target().map(str::to_owned);
    entry.message = Some(message);
    entry.mutation_kind = proposal.kind_name().map(str::to_owned);
    entry.idempotency_key = text(&proposal.idempotency_key).map(str::to_owned);
    entry.steering = Some(audit.clone());
    entry
}

/// How one proposal of a steer call ended.
#[derive(Debug, Clone)]
pub struct ItemResult {
    pub kind: String,
    pub accepted: bool,
    pub deduped: bool,
    pub rejected_reasons: Vec<String>,
    pub audit: Value,
}

/// The outcome of a steer call: per-proposal results, and the ledger entries to publish.
#[derive(Debug, Clone)]
pub struct Applied {
    pub results: Vec<ItemResult>,
    pub entries: Vec<LedgerEntry>,
    pub accepted: bool,
}

impl Applied {
    /// `index <i>: <reasons>` for every rejected proposal.
    pub fn rejected_lines(&self) -> Vec<String> {
        self.results
            .iter()
            .enumerate()
            .filter(|(_, result)| !result.accepted)
            .map(|(index, result)| format!("index {index}: {}", result.rejected_reasons.join("; ")))
            .collect()
    }
}

/// Validates and applies `items` in order, each against the plan as the earlier ones left it. One
/// rejection rejects the whole call and applies nothing; a repeat of an earlier accepted proposal
/// (same idempotency key, else same signature) is reported as deduped and not applied again.
pub fn apply(
    plan: &mut Plan,
    ledger: &[LedgerEntry],
    items: &[Item],
    batch: bool,
    now: &str,
) -> UlwResult<Applied> {
    let mut working = plan.clone();
    let mut results: Vec<ItemResult> = Vec::with_capacity(items.len());
    let mut fresh: Vec<LedgerEntry> = Vec::new();
    let mut seen: Vec<Value> = Vec::new();
    for item in items {
        let kind = item.proposal.kind_name().unwrap_or_default().to_owned();
        if let Some(token) = item.proposal.token()
            && let Some(mut audit) = earlier_audit(ledger, &seen, token)
        {
            if let Some(fields) = audit.as_object_mut() {
                fields.remove("before");
                fields.remove("after");
            }
            audit["deduped"] = json!(true);
            results.push(ItemResult {
                kind,
                accepted: true,
                deduped: true,
                rejected_reasons: Vec::new(),
                audit,
            });
            continue;
        }
        let verdict = evaluate(&working, item);
        match &verdict.action {
            Some(action) if verdict.accepted() => {
                let before = working.clone();
                let targets = apply_action(&mut working, action, &item.proposal, now);
                let changed = changed_ids(&before, &working)?;
                let snapshots = (snapshot(&before, &changed)?, snapshot(&working, &changed)?);
                let audit = audit_json(item, &targets, &verdict, true, Some(snapshots));
                fresh.push(accepted_entry(&kind, item, &audit, &targets, now));
                seen.push(audit.clone());
                results.push(ItemResult {
                    kind,
                    accepted: true,
                    deduped: false,
                    rejected_reasons: Vec::new(),
                    audit,
                });
            }
            _ => {
                let audit = audit_json(item, &item.proposal.all_targets(), &verdict, false, None);
                results.push(ItemResult {
                    kind,
                    accepted: false,
                    deduped: false,
                    rejected_reasons: verdict.reasons(),
                    audit,
                });
            }
        }
    }

    let rejected = results.iter().any(|result| !result.accepted);
    if rejected {
        let applied = Applied {
            accepted: false,
            entries: Vec::new(),
            results,
        };
        return Ok(with_rejection_entry(applied, items, batch, now));
    }
    if fresh.is_empty() {
        return Ok(Applied {
            results,
            entries: Vec::new(),
            accepted: true,
        });
    }
    let before_batches = to_json(&plan.validation_batches)?;
    let after_batches = to_json(&working.validation_batches)?;
    if before_batches != after_batches {
        let mut entry = LedgerEntry::new("batch_updated", now);
        entry.before = Some(before_batches);
        entry.after = Some(after_batches);
        fresh.push(entry);
    }
    *plan = working;
    Ok(Applied {
        results,
        entries: fresh,
        accepted: true,
    })
}

/// A rejected call publishes one `steering_rejected` entry; proposals that were fine on their own
/// are reported as not applied.
fn with_rejection_entry(mut applied: Applied, items: &[Item], batch: bool, now: &str) -> Applied {
    for result in &mut applied.results {
        if result.accepted && !result.deduped {
            result.accepted = false;
            result.rejected_reasons =
                vec!["not applied: another proposal of this call was rejected".to_owned()];
            result.audit["invariant"]["accepted"] = json!(false);
        }
    }
    let lines = applied.rejected_lines();
    let entry = match (batch, items.first(), applied.results.first()) {
        (false, Some(item), Some(result)) => {
            rejected_entry(item, &result.audit, lines.join("; "), now)
        }
        _ => {
            let mut entry = LedgerEntry::new("steering_rejected", now);
            entry.message = Some(lines.join("; "));
            entry.steering = Some(json!({ "batch": true, "itemCount": items.len() }));
            entry
        }
    };
    applied.entries = vec![entry];
    applied
}
