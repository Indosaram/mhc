//! `create-goals`: derives the stories from a brief and publishes the first revision, or with
//! `--force` a replacing one that continues the revision numbering.

use super::{Ctx, Reply};
use crate::args::Args;
use crate::batches;
use crate::error::{UlwError, UlwResult};
use crate::model::{LedgerEntry, Plan, now_rfc3339, to_json};
use crate::rules;
use crate::store::{self, SessionPaths};
use serde_json::json;

pub fn run(ctx: &Ctx, args: &Args) -> UlwResult<Reply> {
    let brief = read_brief(ctx, args)?;
    let mode = codex_goal_mode(args)?;
    let force = args.flag("force");
    let paths = &ctx.paths;
    let now = now_rfc3339();
    let rel = paths.rel_dir();
    let goals_path = format!("{rel}/goals.json");
    let ledger_path = format!("{rel}/ledger.jsonl");
    let brief_path = format!("{rel}/brief.md");
    let stories = rules::stories_from_brief(&brief, &now);
    let story_ids: Vec<String> = stories.iter().map(|story| story.id.clone()).collect();
    let validation_batches = match args.required("validation-batch-json") {
        Some(value) => batches::parse_batches(&value, &paths.repo_root, &story_ids)?,
        None => Vec::new(),
    };

    let _lock = store::acquire_lock(paths, ctx.lock_wait)?;
    let existing = match store::load(paths) {
        Ok(state) => state,
        Err(_) if force => None,
        Err(error) => return Err(error),
    };
    if let Some(state) = &existing
        && !force
    {
        return Err(plan_exists(paths, rules::is_done(&state.plan)));
    }
    let (previous_revision, previous_ledger) = match existing {
        Some(state) => (state.plan.revision.unwrap_or(0), state.ledger),
        None => (0, Vec::new()),
    };
    let base = previous_revision.max(store::highest_revision_number(paths));

    let count = stories.len();
    let aggregate = mode == "aggregate";
    let plan = Plan {
        version: 1,
        revision: (base > 0).then_some(base),
        brief,
        ledger_reset_revision: (base > 0).then_some(base + 1),
        evidence_layout_version: Some(2),
        created_at: now.clone(),
        updated_at: now.clone(),
        brief_path,
        goals_path: goals_path.clone(),
        ledger_path: ledger_path.clone(),
        codex_goal_mode: Some(mode),
        codex_objective: aggregate.then(|| rules::aggregate_objective(&goals_path, &ledger_path)),
        validation_batches,
        goals: stories,
        ..Plan::default()
    };
    let entry = LedgerEntry::new("plan_created", &now).message(count.to_string());
    let (plan, _) = store::publish(paths, &previous_ledger, plan, vec![entry])?;

    let text = format!(
        "ulw-loop: created {count} {}\n  goals: {}\n  ledger: {}\n  brief: {}",
        if count == 1 { "story" } else { "stories" },
        plan.goals_path,
        plan.ledger_path,
        plan.brief_path
    );
    let json = json!({
        "ok": true,
        "plan": to_json(&plan)?,
        "summary": rules::summary(&plan),
    });
    Ok(Reply::ok(json, text))
}

/// The brief from the first source present: `--brief`, `--brief-file`, `--from-stdin`, then the
/// positional words.
fn read_brief(ctx: &Ctx, args: &Args) -> UlwResult<String> {
    let text = if let Some(text) = args.required("brief") {
        text
    } else if let Some(path) = args.required("brief-file") {
        let full = ctx.paths.repo_root.join(&path);
        std::fs::read_to_string(&full).map_err(|error| {
            UlwError::new(
                "ULW_LOOP_BRIEF_FILE_ERROR",
                format!("could not read the brief file {}: {error}", full.display()),
            )
        })?
    } else if args.flag("from-stdin") {
        match ctx.stdin {
            Some(Ok(text)) => text.clone(),
            Some(Err(reason)) => {
                return Err(UlwError::new(
                    "ULW_LOOP_STDIN_ERROR",
                    format!("could not read the brief from stdin: {reason}"),
                ));
            }
            None => {
                return Err(UlwError::new(
                    "ULW_LOOP_STDIN_ERROR",
                    "--from-stdin was given but no standard input was provided",
                ));
            }
        }
    } else {
        args.positionals().join(" ")
    };
    let text = text.trim().to_owned();
    if text.is_empty() {
        return Err(UlwError::new(
            "ULW_LOOP_BRIEF_REQUIRED",
            "create-goals needs a brief: pass --brief \"<text>\", --brief-file <path>, --from-stdin or the brief as plain words",
        ));
    }
    Ok(text)
}

fn codex_goal_mode(args: &Args) -> UlwResult<String> {
    match args.required("codex-goal-mode") {
        None => Ok("aggregate".to_owned()),
        Some(mode) if mode == "aggregate" || mode == "per_story" => Ok(mode),
        Some(mode) => Err(UlwError::new(
            "ULW_LOOP_CODEX_GOAL_MODE_INVALID",
            format!("--codex-goal-mode must be aggregate or per_story, got \"{mode}\""),
        )
        .with_details(json!({ "mode": mode }))),
    }
}

fn plan_exists(paths: &SessionPaths, done: bool) -> UlwError {
    let goals = format!("{}/goals.json", paths.rel_dir());
    let error = if done {
        UlwError::new(
            "ULW_LOOP_PLAN_EXISTS_COMPLETE",
            format!(
                "the plan at {goals} is already complete. Start fresh state under a new id with --session-id <new-id> and keep passing that id to the later commands; use --force only to overwrite completed evidence on purpose."
            ),
        )
    } else {
        UlwError::new(
            "ULW_LOOP_PLAN_EXISTS",
            format!(
                "a plan already exists at {goals}. Continue it (mhc ulw-loop status --session-id {}), or pass --force to replace it: its ledger entries leave the view while the revision files stay.",
                paths.sid
            ),
        )
    };
    error.with_details(json!({ "goalsPath": goals }))
}
