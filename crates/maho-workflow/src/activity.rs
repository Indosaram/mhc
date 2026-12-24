//! The `omo-dag` footer status and wake source (`docs/cleanroom/specs/task-integration.md` §1 and
//! §3): the nodes of this session's workflow runs, published by `maho_task::activity`.
use crate::addon::existing_scheduler;
use crate::lock;
use crate::scheduler::WorkflowScheduler;
use crate::state::{NodeState, RunStatus, WorkflowRun};
use maho_ext_api::BackgroundTaskStatus;
use maho_task::activity::{ActivitySnapshot, ActivitySource, ActivityUnit, WakeItem};
use maho_task::{ChangeListener, TaskManager, TaskRecord, TaskScope, unique_listener_key};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn run_active(status: RunStatus) -> bool {
    matches!(
        status,
        RunStatus::Pending | RunStatus::Running | RunStatus::Paused
    )
}

fn node_counts(run: &WorkflowRun) -> BackgroundTaskStatus {
    let mut counts = BackgroundTaskStatus::default();
    for node in run.nodes.values() {
        counts.total += 1;
        match node.state {
            // A held run's unfinished nodes are paused, like held tasks (task-integration.md §6).
            NodeState::Scheduled | NodeState::Running | NodeState::Pending | NodeState::Blocked
                if run.held =>
            {
                counts.paused += 1;
            }
            NodeState::Scheduled | NodeState::Running => counts.running += 1,
            NodeState::Pending | NodeState::Blocked => counts.queued += 1,
            NodeState::Paused => counts.paused += 1,
            NodeState::Completed | NodeState::Skipped => counts.completed += 1,
            NodeState::Failed => counts.failed += 1,
            NodeState::Cancelled => {}
        }
    }
    counts
}

/// One footer unit per run (its node counts) and one waiting child per active run. A run the user
/// stopped explicitly stays in the footer but is not waited for: only the user's resume restarts
/// it, so it must not keep the parent busy until then. `awaited` holds the runs whose settle
/// notice will wake the session with their settled node counts; such a run is waited for until
/// that notice is sent, although its record already says it settled.
pub fn dag_snapshot(runs: &[WorkflowRun], awaited: &[(String, usize)]) -> ActivitySnapshot {
    let mut snapshot = ActivitySnapshot {
        awaited: Some(
            awaited
                .iter()
                .map(|(id, settled)| format!("{id}:{settled}"))
                .collect(),
        ),
        ..ActivitySnapshot::default()
    };
    for run in runs {
        let active = run_active(run.status);
        if (active && !run.user_paused) || awaited.iter().any(|(id, _)| *id == run.run_id) {
            snapshot.waiting.push(WakeItem {
                id: run.run_id.clone(),
                description: run.name.clone(),
                started_at_ms: run.created_at,
            });
        }
        snapshot.units.push(ActivityUnit {
            id: run.run_id.clone(),
            active,
            counts: node_counts(run),
        });
    }
    snapshot
}

struct Bound {
    session_id: String,
    root: PathBuf,
    manager: Arc<TaskManager>,
    task_listener: String,
    changed: ChangeListener,
    scheduler: Option<(Arc<WorkflowScheduler>, u64)>,
}

/// The `omo-dag` source: runs of the bound session. Node tasks wake it through the task manager;
/// run records (pause, resume, settle) through the scheduler once this process has one.
pub struct DagActivity {
    scope: TaskScope,
    bound: Mutex<Option<Bound>>,
}

impl DagActivity {
    pub fn new(scope: TaskScope) -> Self {
        Self {
            scope,
            bound: Mutex::default(),
        }
    }
}

impl ActivitySource for DagActivity {
    fn bind(&self, session_id: &str, changed: ChangeListener) {
        self.unbind();
        let manager = self.scope.for_session(session_id).manager();
        let task_listener = unique_listener_key("dag-activity");
        let wake = Arc::clone(&changed);
        manager.set_change_listener(
            &task_listener,
            Some(Arc::new(move |_record: &TaskRecord| wake())),
        );
        *lock(&self.bound) = Some(Bound {
            session_id: session_id.to_owned(),
            root: manager.state().root.clone(),
            manager,
            task_listener,
            changed,
            scheduler: None,
        });
    }

    fn unbind(&self) {
        if let Some(bound) = lock(&self.bound).take() {
            bound
                .manager
                .set_change_listener(&bound.task_listener, None);
            if let Some((scheduler, listener)) = bound.scheduler {
                scheduler.remove_save_listener(listener);
            }
        }
    }

    fn snapshot(&self) -> ActivitySnapshot {
        let (session_id, scheduler) = {
            let mut guard = lock(&self.bound);
            let Some(bound) = guard.as_mut() else {
                return ActivitySnapshot::default();
            };
            if bound.scheduler.is_none()
                && let Some(scheduler) = existing_scheduler(&bound.root)
            {
                let listener = scheduler.add_save_listener(Arc::clone(&bound.changed));
                bound.scheduler = Some((scheduler, listener));
            }
            (
                bound.session_id.clone(),
                bound
                    .scheduler
                    .as_ref()
                    .map(|(scheduler, _)| Arc::clone(scheduler)),
            )
        };
        // Without a scheduler in this process no run of the session is being driven or awaited.
        scheduler.map_or_else(
            || dag_snapshot(&[], &[]),
            |scheduler| {
                // Runs first: a run that settles in between is then still listed as active.
                let runs = scheduler.list(&session_id);
                dag_snapshot(&runs, &scheduler.awaited_runs(&session_id))
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::WorkflowDefinition;
    use crate::state::{NodeRecord, RECORD_VERSION};
    use maho_ext_api::EventBus;
    use maho_task::activity::{
        ActivityReporter, DAG_STATUS_KEY, DAG_WAKE_SOURCE, StatusWindow, TASK_STATUS_KEY,
        TASK_WAKE_SOURCE, TaskActivity, WAKE_SOURCE_STATE_EVENT, WAKE_SOURCE_STATE_REQUEST,
        answer_requests, bus_wake_sink, wake_payload,
    };
    use maho_task::runner::BoxFuture;
    use maho_task::{CancelToken, RunOutcome, RunSpec, TaskExtension, TaskRunner};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    fn run(id: &str, status: RunStatus, nodes: &[(&str, NodeState)]) -> WorkflowRun {
        let definition: WorkflowDefinition =
            serde_json::from_value(json!({"key": "k", "name": "n", "nodes": []}))
                .expect("definition");
        WorkflowRun {
            version: RECORD_VERSION,
            run_id: id.into(),
            key: "k".into(),
            name: format!("{id} name"),
            parent_session: "S".into(),
            root_session: None,
            parent_model: None,
            status,
            definition,
            fingerprint: "f".into(),
            nodes: nodes
                .iter()
                .map(|(node, state)| {
                    let mut record = NodeRecord::new(node, "p".into());
                    record.state = *state;
                    ((*node).to_owned(), record)
                })
                .collect::<BTreeMap<_, _>>(),
            created_at: 7,
            updated_at: 7,
            finished_at: None,
            error: None,
            amendments: 0,
            user_paused: false,
            held: false,
            guidance: Vec::new(),
            diagnostics: Vec::new(),
            warnings: Vec::new(),
            owner_pid: None,
            lease_at: 0,
        }
    }

    /// §1.6 test 6 (run side) and §3.4 test 5 (run side).
    #[test]
    fn running_run_counts_its_nodes_and_waits_once() {
        let runs = [run(
            "wf_1",
            RunStatus::Running,
            &[
                ("a", NodeState::Running),
                ("b", NodeState::Pending),
                ("c", NodeState::Blocked),
            ],
        )];
        let snapshot = dag_snapshot(&runs, &[]);
        let tally = StatusWindow::default()
            .update(&snapshot.units)
            .expect("tally");
        assert_eq!(
            serde_json::to_string(&tally).expect("json"),
            r#"{"running":1,"completed":0,"total":3,"queued":2,"paused":0,"failed":0}"#
        );
        assert_eq!(snapshot.waiting.len(), 1);
        assert_eq!(snapshot.waiting[0].id, "wf_1");
        assert_eq!(snapshot.waiting[0].description, "wf_1 name");
        assert_eq!(snapshot.waiting[0].started_at_ms, 7);
    }

    #[test]
    fn node_states_map_to_footer_fields() {
        let runs = [run(
            "wf_2",
            RunStatus::Paused,
            &[
                ("a", NodeState::Scheduled),
                ("b", NodeState::Paused),
                ("c", NodeState::Completed),
                ("d", NodeState::Skipped),
                ("e", NodeState::Failed),
                ("f", NodeState::Cancelled),
            ],
        )];
        let unit = &dag_snapshot(&runs, &[]).units[0];
        assert!(unit.active);
        assert_eq!(
            unit.counts,
            BackgroundTaskStatus {
                running: 1,
                completed: 2,
                total: 6,
                queued: 0,
                paused: 1,
                failed: 1,
            }
        );
        let settled = [run(
            "wf_3",
            RunStatus::Completed,
            &[("a", NodeState::Completed)],
        )];
        let snapshot = dag_snapshot(&settled, &[]);
        assert!(!snapshot.units[0].active);
        assert!(snapshot.waiting.is_empty());
    }

    /// RevTask #7: the unfinished nodes of a held run count as paused, like held tasks.
    #[test]
    fn held_run_counts_unfinished_nodes_as_paused() {
        let mut held = run(
            "wf_5",
            RunStatus::Paused,
            &[
                ("a", NodeState::Running),
                ("b", NodeState::Blocked),
                ("c", NodeState::Completed),
            ],
        );
        held.held = true;
        let snapshot = dag_snapshot(&[held], &[]);
        assert_eq!(snapshot.units[0].counts.paused, 2);
        assert_eq!(snapshot.units[0].counts.running, 0);
        assert_eq!(snapshot.waiting.len(), 1);
    }

    /// RevTask #6: a run the user paused explicitly stays in the footer but does not keep the
    /// parent waiting.
    #[test]
    fn user_paused_run_is_shown_but_not_waited_for() {
        // Given a run the user stopped.
        let mut stopped = run("wf_4", RunStatus::Paused, &[("a", NodeState::Paused)]);
        stopped.user_paused = true;
        // When the snapshot is taken.
        let snapshot = dag_snapshot(&[stopped], &[]);
        // Then its unit shows the paused node and nothing is waited for.
        assert!(snapshot.units[0].active);
        assert_eq!(snapshot.units[0].counts.paused, 1);
        assert!(snapshot.waiting.is_empty());
    }

    /// `awaitedCount` follows the runs that will wake the session, not the active ones; a run
    /// whose notice is still being sent keeps the parent waiting on both counts.
    #[test]
    fn awaited_runs_are_published_apart_from_active_ones() {
        let runs = [
            run("wf_6", RunStatus::Running, &[("a", NodeState::Running)]),
            run("wf_7", RunStatus::Completed, &[("a", NodeState::Completed)]),
        ];
        let counts = |awaited: &[(String, usize)]| {
            let payload = wake_payload(DAG_WAKE_SOURCE, &dag_snapshot(&runs, awaited));
            (
                payload["activeCount"].clone(),
                payload["awaitedCount"].clone(),
            )
        };
        assert_eq!(counts(&[]), (json!(1), json!(0)));
        assert_eq!(counts(&[("wf_7".to_owned(), 1)]), (json!(2), json!(1)));
    }

    struct IdleRunner;

    impl TaskRunner for IdleRunner {
        fn run<'a>(
            &'a self,
            _spec: &'a RunSpec,
            _cancel: CancelToken,
            _on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
        ) -> BoxFuture<'a, RunOutcome> {
            Box::pin(async { RunOutcome::default() })
        }
    }

    /// §3.4 test 3: with nothing running, a request is answered by both producers with zero.
    #[tokio::test]
    async fn both_producers_answer_a_request_with_zero() {
        let dir = tempfile::tempdir().expect("tmp");
        let scope = TaskScope::detached(
            TaskExtension {
                agent_dir: Some(dir.path().join("agent")),
                runner: Arc::new(IdleRunner),
                available_models: Arc::new(Vec::<String>::new),
                isolation: None,
                observers: Vec::new(),
                hooks: Default::default(),
                addons: Vec::new(),
            },
            dir.path().to_path_buf(),
            "S",
            json!({}),
        );
        let events = EventBus::default();
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let sink = Arc::clone(&seen);
        let _listen = events.on(
            WAKE_SOURCE_STATE_EVENT,
            Arc::new(move |payload: &Value| lock(&sink).push(payload.clone())),
        );
        let tasks = ActivityReporter::new(
            TASK_STATUS_KEY,
            TASK_WAKE_SOURCE,
            Arc::new(TaskActivity::new(scope.clone())),
            bus_wake_sink(events.clone()),
        );
        let runs = ActivityReporter::new(
            DAG_STATUS_KEY,
            DAG_WAKE_SOURCE,
            Arc::new(DagActivity::new(scope)),
            bus_wake_sink(events.clone()),
        );
        let _task_answers = answer_requests(&events, &tasks);
        let _run_answers = answer_requests(&events, &runs);
        tasks.start("S", None);
        runs.start("S", None);
        lock(&seen).clear();
        events.emit(WAKE_SOURCE_STATE_REQUEST, &json!({}));
        let answered = lock(&seen).clone();
        let mut sources: Vec<&str> = answered
            .iter()
            .map(|payload| payload["source"].as_str().expect("source"))
            .collect();
        sources.sort_unstable();
        assert_eq!(sources, [DAG_WAKE_SOURCE, TASK_WAKE_SOURCE]);
        assert!(
            answered.iter().all(|payload| payload["activeCount"] == 0),
            "{answered:?}"
        );
        // Only runs can hold a print run; a background task publishes no count.
        for payload in &answered {
            let expected = (payload["source"] == DAG_WAKE_SOURCE).then(|| json!(0));
            assert_eq!(payload.get("awaitedCount"), expected.as_ref());
        }
    }
}
