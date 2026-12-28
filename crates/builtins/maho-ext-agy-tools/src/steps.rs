//! `update_steps`: the checklist, kept in mhc's todo list so its panel shows it.

use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::Host;

#[derive(Deserialize)]
struct Args {
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    title: String,
    status: String,
}

const PHASE: &str = "Steps";

pub async fn update_steps(host: &Host, args: Value) -> Result<String, String> {
    let args: Args =
        serde_json::from_value(args).map_err(|error| format!("invalid arguments: {error}"))?;
    for call in todo_calls(&args.steps)? {
        host.call("todo", call).await?;
    }
    Ok("OK".into())
}

/// The todo operations that turn any earlier list into `steps`.
fn todo_calls(steps: &[Step]) -> Result<Vec<Value>, String> {
    let mut ops = Vec::new();
    let titles = unique_titles(steps);
    for (index, (step, title)) in steps.iter().zip(&titles).enumerate() {
        let op = match step.status.as_str() {
            "pending" => continue,
            "in_progress" => "start",
            "done" => "done",
            "skipped" | "failed" => "drop",
            other => {
                return Err(format!(
                    "step {} has invalid status {other:?}; use pending, in_progress, done, skipped or failed",
                    index + 1
                ));
            }
        };
        ops.push((op, json!({"op": op, "task": title})));
    }
    if steps.is_empty() {
        return Ok(vec![json!({"op": "rm"})]);
    }
    // Finished steps first: closing one promotes the next open step, which `start` then corrects.
    ops.sort_by_key(|(op, _)| *op == "start");
    let init = json!({"op": "init", "list": [{"phase": PHASE, "items": titles}]});
    Ok(std::iter::once(init)
        .chain(ops.into_iter().map(|(_, call)| call))
        .collect())
}

/// The todo list addresses a task by its text, so a repeated title gets a number.
fn unique_titles(steps: &[Step]) -> Vec<String> {
    let mut titles: Vec<String> = Vec::with_capacity(steps.len());
    for step in steps {
        let mut title = step.title.clone();
        let mut copy = 1;
        while titles.contains(&title) {
            copy += 1;
            title = format!("{} ({copy})", step.title);
        }
        titles.push(title);
    }
    titles
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(title: &str, status: &str) -> Step {
        Step {
            title: title.into(),
            status: status.into(),
        }
    }

    #[test]
    fn the_list_is_replaced_and_the_current_step_is_started_last() {
        let calls = todo_calls(&[
            step("Read code", "done"),
            step("Fix bug", "in_progress"),
            step("Fix bug", "skipped"),
            step("Run tests", "pending"),
        ])
        .expect("calls");
        assert_eq!(
            calls,
            [
                json!({"op": "init", "list": [{"phase": "Steps", "items": ["Read code", "Fix bug", "Fix bug (2)", "Run tests"]}]}),
                json!({"op": "done", "task": "Read code"}),
                json!({"op": "drop", "task": "Fix bug (2)"}),
                json!({"op": "start", "task": "Fix bug"}),
            ]
        );
    }

    #[test]
    fn an_unknown_status_names_the_step() {
        assert_eq!(
            todo_calls(&[step("A", "pending"), step("B", "doing")]),
            Err("step 2 has invalid status \"doing\"; use pending, in_progress, done, skipped or failed".into())
        );
    }
}
