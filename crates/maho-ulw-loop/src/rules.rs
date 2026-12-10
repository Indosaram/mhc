//! Domain rules: deriving stories from a brief, ids and default criteria, resolution and completion,
//! the essential criterion set, summaries, objectives and blocker classification.

use crate::model::{Criterion, Plan, Story};
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

const OBJECTIVE_LIMIT_UTF16: usize = 1200;
const TITLE_LIMIT_UTF16: usize = 72;
const TITLE_CUT_UTF16: usize = 69;
const SLUG_LIMIT: usize = 36;

/// Signature of the only blocker class the CLI recognizes (interface fact).
pub const EXTERNAL_AUTHORIZATION_SIGNATURE: &str = "EXTERNAL_AUTHORIZATION_REQUIRED";
/// The same-signature occurrence that turns a story into `needs_user_decision`.
pub const DECISION_THRESHOLD: u64 = 3;

static LIST_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:[-*+]|\d+[.)])\s+(.*)$").expect("list line pattern"));

/// Collapses whitespace runs to single spaces and trims.
pub fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

fn utf16_prefix(text: &str, limit: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for ch in text.chars() {
        used += ch.len_utf16();
        if used > limit {
            break;
        }
        out.push(ch);
    }
    out
}

/// Story objectives derived from a brief: list lines, else paragraphs, else one generic objective.
pub fn brief_objectives(brief: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    for line in brief.lines() {
        if let Some(captures) = LIST_LINE.captures(line) {
            let text = utf16_prefix(&collapse_ws(&captures[1]), OBJECTIVE_LIMIT_UTF16);
            if !text.is_empty() && !items.contains(&text) {
                items.push(text);
            }
        }
    }
    if !items.is_empty() {
        return items;
    }
    fn flush(paragraph: &mut Vec<&str>, paragraphs: &mut Vec<String>) {
        let joined = paragraph.join("\n");
        paragraph.clear();
        let trimmed = joined.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return;
        }
        let text = utf16_prefix(&collapse_ws(trimmed), OBJECTIVE_LIMIT_UTF16);
        if !text.is_empty() {
            paragraphs.push(text);
        }
    }
    let mut paragraph: Vec<&str> = Vec::new();
    let mut paragraphs: Vec<String> = Vec::new();
    for line in brief.lines() {
        if line.trim().is_empty() {
            flush(&mut paragraph, &mut paragraphs);
        } else {
            paragraph.push(line);
        }
    }
    flush(&mut paragraph, &mut paragraphs);
    if !paragraphs.is_empty() {
        return paragraphs;
    }
    vec!["Deliver the outcome described in the brief.".to_owned()]
}

/// First non-empty line of the objective, shortened past 72 UTF-16 units.
pub fn title_for(objective: &str) -> String {
    let line = objective
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if utf16_len(line) > TITLE_LIMIT_UTF16 {
        format!("{}...", utf16_prefix(line, TITLE_CUT_UTF16))
    } else {
        line.to_owned()
    }
}

pub fn slug_for(title: &str) -> String {
    let mut slug = String::new();
    for ch in title.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            slug.push(ch);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let capped: String = slug.trim_matches('-').chars().take(SLUG_LIMIT).collect();
    capped.trim_end_matches('-').to_owned()
}

/// `G<NNN>-<slug>` for a 1-based index; `G<NNN>` when the slug is empty.
pub fn story_id(index: usize, title: &str) -> String {
    let slug = slug_for(title);
    if slug.is_empty() {
        format!("G{index:03}")
    } else {
        format!("G{index:03}-{slug}")
    }
}

/// `G<NNN>` with NNN = highest numeric `G` prefix in the plan plus `offset`.
pub fn next_plain_id(plan: &Plan, offset: usize) -> String {
    let highest = plan
        .goals
        .iter()
        .filter_map(|story| {
            let digits: String = story
                .id
                .strip_prefix('G')?
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            digits.parse::<usize>().ok()
        })
        .max()
        .unwrap_or(0);
    format!("G{:03}", highest + offset)
}

fn revise_command(goal_id: &str, criterion_id: &str) -> String {
    format!(
        "mhc ulw-loop steer --kind revise_criterion --source finding --goal-id {goal_id} \
         --criterion-id {criterion_id} --scenario \"…\" --expected-evidence \"…\" --evidence \"…\" \
         --rationale \"…\""
    )
}

/// The three placeholder criteria every new story starts with.
pub fn default_criteria(goal_id: &str) -> Vec<Criterion> {
    [
        ("C001", "happy", true, "main success path"),
        ("C002", "edge", true, "boundary or unusual input"),
        ("C003", "regression", false, "previously working behaviour"),
    ]
    .into_iter()
    .map(|(id, user_model, essential, focus)| {
        let command = revise_command(goal_id, id);
        Criterion {
            id: id.to_owned(),
            scenario: format!(
                "Placeholder ({focus}): describe the concrete scenario to exercise. Replace with: {command}"
            ),
            user_model: user_model.to_owned(),
            expected_evidence: format!(
                "Placeholder: name the observable evidence that proves it. Replace with: {command}"
            ),
            essential: Some(essential),
            captured_evidence: None,
            status: "pending".to_owned(),
            ..Criterion::default()
        }
    })
    .collect()
}

pub fn new_story(id: String, title: String, objective: String, now: &str) -> Story {
    let criteria = default_criteria(&id);
    Story {
        id,
        title,
        objective,
        status: "pending".to_owned(),
        success_criteria: criteria,
        attempt: 0,
        created_at: now.to_owned(),
        updated_at: now.to_owned(),
        ..Story::default()
    }
}

/// Stories for a brief, ids and titles derived as the layout rules require.
pub fn stories_from_brief(brief: &str, now: &str) -> Vec<Story> {
    brief_objectives(brief)
        .into_iter()
        .enumerate()
        .map(|(index, objective)| {
            let title = title_for(&objective);
            new_story(story_id(index + 1, &title), title, objective, now)
        })
        .collect()
}

fn replacements_complete(plan: &Plan, story: &Story) -> bool {
    !story.superseded_by.is_empty()
        && story.superseded_by.iter().all(|id| {
            plan.story(id)
                .is_some_and(|replacement| replacement.status == "complete")
        })
}

pub fn is_resolved(plan: &Plan, story: &Story) -> bool {
    if story.is_steering_blocked() {
        return false;
    }
    if story.status == "complete" {
        return true;
    }
    if story.is_superseded() && replacements_complete(plan, story) {
        return true;
    }
    story.status == "review_blocked" && replacements_complete(plan, story)
}

pub fn is_done(plan: &Plan) -> bool {
    plan.aggregate_completion
        .as_ref()
        .is_some_and(|completion| completion.status == "complete")
        || plan.goals.iter().all(|story| is_resolved(plan, story))
}

pub fn is_final_candidate(plan: &Plan, id: &str) -> bool {
    let Some(target) = plan.story(id) else {
        return false;
    };
    if is_resolved(plan, target) {
        return false;
    }
    plan.goals
        .iter()
        .filter(|story| story.id != id)
        .all(|story| {
            is_resolved(plan, story)
                || (!story.superseded_by.is_empty()
                    && story.superseded_by.iter().all(|replacement| {
                        replacement == id
                            || plan
                                .story(replacement)
                                .is_some_and(|other| other.status == "complete")
                    }))
        })
}

pub fn is_schedulable(story: &Story) -> bool {
    !story.is_superseded() && !story.is_steering_blocked()
}

/// The essential criteria; the `happy` criterion when none is marked; `None` when neither exists.
pub fn essential_set(story: &Story) -> Option<Vec<&Criterion>> {
    let marked: Vec<&Criterion> = story
        .success_criteria
        .iter()
        .filter(|criterion| criterion.essential != Some(false))
        .collect();
    if !marked.is_empty() {
        return Some(marked);
    }
    story
        .success_criteria
        .iter()
        .find(|criterion| criterion.user_model == "happy")
        .map(|criterion| vec![criterion])
}

pub fn essential_pass(story: &Story) -> bool {
    essential_set(story).is_some_and(|set| set.iter().all(|criterion| criterion.is_pass()))
}

pub fn all_pass(story: &Story) -> bool {
    story.success_criteria.iter().all(Criterion::is_pass)
}

pub fn summary(plan: &Plan) -> Value {
    let count = |status: &str| {
        plan.goals
            .iter()
            .filter(|story| story.status == status)
            .count()
    };
    let criteria: Vec<&Criterion> = plan
        .goals
        .iter()
        .flat_map(|story| story.success_criteria.iter())
        .collect();
    let criteria_count = |status: &str| {
        criteria
            .iter()
            .filter(|criterion| criterion.status == status)
            .count()
    };
    json!({
        "total": plan.goals.len(),
        "pending": count("pending"),
        "in_progress": count("in_progress"),
        "complete": count("complete"),
        "failed": count("failed"),
        "blocked": count("blocked"),
        "review_blocked": count("review_blocked"),
        "needs_user_decision": count("needs_user_decision"),
        "superseded": plan.goals.iter().filter(|story| story.is_superseded()).count(),
        "criteria": {
            "total": criteria.len(),
            "pass": criteria_count("pass"),
            "pending": criteria_count("pending"),
            "fail": criteria_count("fail"),
            "blocked": criteria_count("blocked"),
        },
    })
}

/// The aggregate driver objective a new plan carries.
pub fn aggregate_objective(goals_path: &str, ledger_path: &str) -> String {
    format!(
        "Finish the whole ulw-loop plan in {goals_path} (ledger {ledger_path}), including any \
         stories added to it later, while honouring every constraint of the original brief."
    )
}

/// The objective the driver goal must carry for this story.
pub fn expected_objective(plan: &Plan, story: Option<&Story>) -> String {
    if plan.is_aggregate()
        && let Some(objective) = &plan.codex_objective
    {
        return objective.clone();
    }
    story
        .map(|story| story.objective.clone())
        .or_else(|| plan.codex_objective.clone())
        .unwrap_or_default()
}

pub fn accepted_objectives(plan: &Plan, story: Option<&Story>) -> Vec<String> {
    let mut accepted = vec![collapse_ws(&expected_objective(plan, story))];
    accepted.extend(
        plan.codex_objective_aliases
            .iter()
            .map(|alias| collapse_ws(alias)),
    );
    accepted
}

/// The session directory segment of `goalsPath`.
pub fn session_of(plan: &Plan) -> String {
    let parts: Vec<&str> = plan.goals_path.split('/').collect();
    if parts.len() >= 2 {
        parts[parts.len() - 2].to_owned()
    } else {
        String::new()
    }
}

/// `.omo/evidence/ulw/<sid>/<goalId>/a<attempt>`.
pub fn attempt_dir(sid: &str, story: &Story) -> String {
    format!(".omo/evidence/ulw/{sid}/{}/a{}", story.id, story.attempt)
}

pub fn evidence_root(sid: &str) -> String {
    format!(".omo/evidence/ulw/{sid}")
}

/// A recognized blocker: its signature and the decision the user must take.
#[derive(Debug, Clone, PartialEq)]
pub struct BlockerClass {
    pub signature: String,
    pub required_decision: String,
}

static URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[a-z][a-z0-9+.-]*://\S+").expect("url pattern"));

/// Classifies failed/blocked evidence as an external-authorization blocker when it pairs an
/// authorization term with a missing term.
pub fn classify_blocker(evidence: &str) -> Option<BlockerClass> {
    let lowered = evidence.to_lowercase();
    let without_urls = URL.replace_all(&lowered, " ");
    let cleaned: String = without_urls
        .chars()
        .map(|ch| {
            if matches!(
                ch,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ':' | ','
            ) {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let words: Vec<&str> = cleaned
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|word| !word.is_empty())
        .collect();
    let authorization = words.iter().any(|word| {
        ["auth", "credential", "permission", "scope"]
            .iter()
            .any(|prefix| word.starts_with(prefix))
            || matches!(
                *word,
                "token" | "access" | "unauthorized" | "forbidden" | "401" | "403"
            )
    });
    let missing = words.iter().any(|word| {
        matches!(
            *word,
            "unset" | "missing" | "required" | "requires" | "without"
        ) || word.starts_with("omit")
    }) || words
        .windows(2)
        .any(|pair| pair[0] == "not" && (pair[1] == "set" || pair[1] == "available"));
    (authorization && missing).then(|| BlockerClass {
        signature: EXTERNAL_AUTHORIZATION_SIGNATURE.to_owned(),
        required_decision: format!(
            "{EXTERNAL_AUTHORIZATION_SIGNATURE}: the user must provide or grant the missing \
             authorization before this story can be retried"
        ),
    })
}
