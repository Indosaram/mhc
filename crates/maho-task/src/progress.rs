//! Live progress of foreground tasks through the tool call's update callback
//! (`docs/cleanroom/specs/task-integration.md` §7.3).
use crate::manager::TaskManager;
use crate::record::{TaskRecord, now_ms};
use crate::summary::{format_elapsed, format_spend};
use crate::usage::REFRESH_INTERVAL;
use maho_ext_api::{ToolContent, ToolError, ToolResult};
use serde_json::{Value, json};
use std::sync::Arc;

/// The tool call's partial-result callback (`ToolCall::on_update`).
pub type ProgressSink = Arc<dyn Fn(ToolResult) -> Result<(), ToolError> + Send + Sync>;

/// One line per child: label, status, elapsed time, turns, tool calls, spend and activity.
pub fn progress_line(record: &TaskRecord, now: u64) -> String {
    let mut parts = vec![
        record.display_label().to_owned(),
        record.status.as_str().to_owned(),
        format_elapsed(now.saturating_sub(record.started_at_ms)),
        format!("turns:{}", record.turns.unwrap_or(0)),
        format!("tools:{}", record.tool_calls.unwrap_or(0)),
    ];
    if let Some(cost) = record.cost_usd {
        parts.push(format_spend(cost));
    }
    let mut line = parts.join("  ");
    if let Some(activity) = record.activity.as_deref() {
        line.push_str("  — ");
        line.push_str(activity);
    }
    line
}

/// The partial result for `records`.
pub fn progress_result(records: &[TaskRecord], now: u64) -> ToolResult {
    let text = records
        .iter()
        .map(|record| progress_line(record, now))
        .collect::<Vec<_>>()
        .join("\n");
    let items: Vec<Value> = records
        .iter()
        .map(|record| {
            json!({
                "id": record.id,
                "label": record.display_label(),
                "agent": record.agent,
                "status": record.status.as_str(),
                "elapsed_ms": now.saturating_sub(record.started_at_ms),
                "turns": record.turns,
                "tool_calls": record.tool_calls,
                "cost_usd": record.cost_usd,
                "activity": record.activity,
            })
        })
        .collect();
    ToolResult {
        content: vec![ToolContent::text(text)],
        details: Some(json!({"partial": true, "progress": items})),
        structured_content: None,
        is_error: None,
    }
}

/// Sends a partial result for the tasks `ids` at most once per [`REFRESH_INTERVAL`]; never
/// returns (the caller drops it once the tasks settle).
pub async fn report(manager: &TaskManager, ids: &[String], sink: &ProgressSink) {
    let mut ticks = tokio::time::interval(REFRESH_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticks.tick().await;
    loop {
        ticks.tick().await;
        let records: Vec<TaskRecord> = ids.iter().filter_map(|id| manager.get(id)).collect();
        if records.is_empty() {
            continue;
        }
        // A refused update only loses this frame; the next tick sends a fresh one.
        let _ = sink(progress_result(&records, now_ms()));
    }
}

/// Waits for `ids` while reporting their progress through `sink` (when there is one).
pub async fn wait_with_progress(
    manager: &TaskManager,
    ids: &[String],
    sink: Option<&ProgressSink>,
) {
    let waiting = async {
        for id in ids {
            manager.wait(id, None).await;
        }
    };
    match sink {
        Some(sink) => {
            tokio::select! {
                () = waiting => {}
                () = report(manager, ids, sink) => {}
            }
        }
        None => waiting.await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::bundled_agents;
    use crate::manager::{SpawnRequest, TaskManagerOptions};
    use crate::models::ModelChoice;
    use crate::record::StateDir;
    use crate::runner::{BoxFuture, CancelToken, RunOutcome, RunSpec, TaskRunner};
    use crate::settings::TaskSettings;
    use maho_lsp::hooks::HookChain;
    use std::sync::Mutex;
    use std::time::Duration;

    /// Writes three assistant turns into the child session, then runs until cancelled.
    struct ThreeTurns;

    impl TaskRunner for ThreeTurns {
        fn run<'a>(
            &'a self,
            spec: &'a RunSpec,
            cancel: CancelToken,
            on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
        ) -> BoxFuture<'a, RunOutcome> {
            Box::pin(async move {
                on_start(None);
                std::fs::create_dir_all(&spec.sessions_dir).expect("sessions");
                let turn = json!({"type": "message", "message": {"role": "assistant",
                    "content": [{"type": "text", "text": "working"}],
                    "usage": {"input": 1, "output": 1, "cost": {"total": 0.01}}}})
                .to_string();
                std::fs::write(
                    spec.sessions_dir.join(format!("{}.jsonl", spec.session_id)),
                    format!("{turn}\n{turn}\n{turn}\n"),
                )
                .expect("session");
                cancel.cancelled().await;
                RunOutcome {
                    cancelled: true,
                    ..RunOutcome::default()
                }
            })
        }
    }

    /// task-integration.md §7.4 test 3, on tokio's paused clock.
    #[tokio::test(start_paused = true)]
    async fn given_a_foreground_child_with_three_turns_then_progress_reports_them() {
        let dir = tempfile::tempdir().expect("tmp");
        let manager = TaskManager::new(TaskManagerOptions {
            state: StateDir::new(dir.path().join("state")),
            settings: TaskSettings::default(),
            runner: Arc::new(ThreeTurns),
            isolation: None,
            observers: Vec::new(),
            hooks: HookChain::default(),
            depth: 0,
        });
        let record = manager
            .start(SpawnRequest {
                agent: bundled_agents().remove(0),
                task: "probe".into(),
                context: None,
                name: Some("Probe".into()),
                choice: ModelChoice::default(),
                cwd: dir.path().to_path_buf(),
                background: false,
                isolated: false,
                group: None,
                pane: None,
                quiet: false,
                owner_session: None,
                root_session: None,
                owner_kind: None,
                options: Default::default(),
            })
            .expect("start");
        let seen: Arc<Mutex<Vec<(tokio::time::Instant, String)>>> = Arc::default();
        let (reached, mut reached_rx) = tokio::sync::watch::channel(false);
        let log = Arc::clone(&seen);
        let sink: ProgressSink = Arc::new(move |result: ToolResult| {
            let text = match result.content.first() {
                Some(ToolContent::Text { text, .. }) => text.clone(),
                _ => String::new(),
            };
            if text.contains("turns:3") {
                reached.send_replace(true);
            }
            log.lock()
                .expect("log")
                .push((tokio::time::Instant::now(), text));
            Ok(())
        });
        let ids = vec![record.id.clone()];
        let waiter = {
            let manager = Arc::clone(&manager);
            let ids = ids.clone();
            tokio::spawn(async move { wait_with_progress(&manager, &ids, Some(&sink)).await })
        };
        tokio::time::timeout(Duration::from_secs(60), reached_rx.wait_for(|done| *done))
            .await
            .expect("progress mentioned three turns")
            .expect("watch");
        manager.cancel(&record.id);
        tokio::time::timeout(Duration::from_secs(60), waiter)
            .await
            .expect("the wait ended")
            .expect("join");
        let seen = seen.lock().expect("log").clone();
        assert!(!seen.is_empty());
        for pair in seen.windows(2) {
            assert!(
                pair[1].0.duration_since(pair[0].0) >= REFRESH_INTERVAL,
                "updates closer than the refresh interval"
            );
        }
        assert!(seen.iter().any(|(_, text)| text.contains("Probe")));
    }
}
