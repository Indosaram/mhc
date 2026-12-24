//! The `maho-task` integration: [`TaskExecutor`] runs each node as a background delegated task
//! (same agent, category and model rules as the `task` tool), and [`WorkflowAddon`] contributes
//! the `workflow` tool and `/dag` to the task extension, so both share its depth gate, state
//! directory and concurrency limit.
use crate::dag;
use crate::executor::{
    BoxFuture, ChildOutcome, ChildProbe, NodeExecutor, NodeRequest, SendOutcome, StartError,
};
use crate::lock;
use crate::scheduler::{SchedulerOptions, WorkflowScheduler};
use crate::settings::DagSettings;
use crate::skills::{DirSkillResolver, SkillResolver, skill_roots};
use crate::state::codes;
use crate::store::WorkflowStore;
use crate::tool::{self, Caller, TOOL_NAME};
use maho_ext_api::{DeliverAs, ToolContent, ToolResult};
use maho_task::{
    AddonCommand, AddonRpcHandler, AddonRpcMethod, AddonTool, HoldChange, TaskAddon, TaskManager,
    TaskRecord, TaskScope, TaskStatus,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// How often a re-attached child owned by an ended process is checked for exit. Children started
/// here are awaited through the task manager without polling.
const ORPHAN_CHECK: Duration = Duration::from_secs(2);

/// Runs nodes as `maho-task` background tasks.
pub struct TaskExecutor {
    scope: TaskScope,
}

impl TaskExecutor {
    pub fn new(scope: TaskScope) -> Self {
        Self { scope }
    }

    fn manager(&self) -> Arc<TaskManager> {
        self.scope.manager()
    }
}

/// The child outcome of a settled task record.
pub fn outcome_of(record: &TaskRecord, output: String) -> ChildOutcome {
    match record.status {
        TaskStatus::Completed => ChildOutcome::Completed { output },
        TaskStatus::Cancelled => ChildOutcome::Cancelled,
        TaskStatus::Interrupted => ChildOutcome::Interrupted {
            message: "the process that ran the child ended before it reported back".to_owned(),
        },
        // A spawn or wait error (no exit code) is the host's problem; a child that exited with a
        // code failed on its own, also when its error carries a credential remedy line
        // (task.md Delta D3), which another automatic attempt would not fix.
        TaskStatus::Failed => match (&record.error, record.exit_code) {
            (Some(error), None) => ChildOutcome::Failed {
                message: error.clone(),
                infrastructure: true,
            },
            (Some(error), Some(_)) => ChildOutcome::Failed {
                message: error.clone(),
                infrastructure: false,
            },
            (None, code) => ChildOutcome::Failed {
                message: match code {
                    Some(code) => format!("the child exited with code {code}"),
                    None => "the child ended without an exit code".to_owned(),
                },
                infrastructure: false,
            },
        },
        TaskStatus::Queued | TaskStatus::Running => ChildOutcome::Interrupted {
            message: "the child is still active".to_owned(),
        },
    }
}

impl NodeExecutor for TaskExecutor {
    fn start(&self, request: &NodeRequest) -> Result<String, StartError> {
        let mut item = serde_json::Map::new();
        item.insert("task".into(), json!(request.prompt));
        if let Some(category) = &request.category {
            item.insert("category".into(), json!(category));
        }
        if let Some(agent) = &request.subagent_type {
            item.insert("agent".into(), json!(agent));
        }
        if let Some(model) = &request.model {
            item.insert("model".into(), json!(model));
        }
        item.insert("name".into(), json!(format!("wf-{}", request.node_id)));
        // The run's stored parent model is the last candidate (Delta D1); a run recorded before
        // the field uses the current session's model.
        let mut spawn = self
            .scope
            .with_parent_model(request.parent_model.clone())
            .request(&Value::Object(item), None)
            .map_err(|message| StartError {
                code: codes::PLAN_UNRESOLVED.to_owned(),
                message,
            })?;
        spawn.quiet = true;
        spawn.group = Some(request.run_id.clone());
        spawn.owner_kind = Some(maho_task::OwnerKind::Workflow);
        self.manager()
            .start(spawn)
            .map(|record| record.id)
            .map_err(|message| StartError {
                code: codes::START_FAILED.to_owned(),
                message,
            })
    }

    fn wait(&self, task_id: &str) -> BoxFuture<'static, ChildOutcome> {
        let manager = self.manager();
        let id = task_id.to_owned();
        Box::pin(async move {
            loop {
                let Some(record) = manager.wait(&id, None).await else {
                    return ChildOutcome::Failed {
                        message: format!("task {id} disappeared"),
                        infrastructure: true,
                    };
                };
                if record.status.is_active() {
                    tokio::time::sleep(ORPHAN_CHECK).await;
                    continue;
                }
                let output = manager.state().read_output(&id);
                return outcome_of(&record, output);
            }
        })
    }

    fn cancel(&self, task_id: &str) -> Result<(), String> {
        self.manager().try_cancel(task_id).map(drop)
    }

    fn send(&self, task_id: &str, message: &str) -> SendOutcome {
        let manager = self.manager();
        match manager.get(task_id) {
            // Children are non-interactive processes: a running one cannot take a message.
            Some(record) if record.status.is_active() => SendOutcome::NotContinuable,
            Some(_) => match manager.resume(task_id, Some(message), true) {
                Ok(_) => SendOutcome::FollowUp,
                Err(_) => SendOutcome::NotContinuable,
            },
            None => SendOutcome::NotContinuable,
        }
    }

    fn probe(&self, task_id: &str) -> ChildProbe {
        let manager = self.manager();
        match manager.get(task_id) {
            None => ChildProbe::Missing,
            Some(record) if record.status.is_active() => ChildProbe::Running,
            Some(record) if record.status == TaskStatus::Interrupted => ChildProbe::Lost,
            Some(record) => {
                ChildProbe::Settled(outcome_of(&record, manager.state().read_output(task_id)))
            }
        }
    }

    fn last_activity(&self, task_id: &str) -> Option<u64> {
        let state = self.manager().state().clone();
        [state.log_path(task_id), state.output_path(task_id)]
            .iter()
            .filter_map(|path| std::fs::metadata(path).and_then(|m| m.modified()).ok())
            .filter_map(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .max()
    }
}

static SCHEDULERS: Mutex<Option<HashMap<PathBuf, Arc<WorkflowScheduler>>>> = Mutex::new(None);

/// The scheduler of the task state directory `root`, when this process created one.
pub(crate) fn existing_scheduler(root: &std::path::Path) -> Option<Arc<WorkflowScheduler>> {
    lock(&SCHEDULERS)
        .as_ref()
        .and_then(|map| map.get(root).cloned())
}

/// The `workflow` tool and `/dag` as a task addon.
#[derive(Clone, Debug, Default)]
pub struct WorkflowAddon {
    /// Extra skill roots searched for `load_skills` (after the project's own `<cwd>/.omo/skills` and
    /// `<cwd>/.agents/skills`, which only a trusted project adds), e.g. the agent dir's `skills/`.
    /// The bundled root is always added last, resolved by the shared `maho-skills` resolver
    /// (Delta D2).
    pub skill_roots: Vec<PathBuf>,
}

/// The `load_skills` lookup of the session that owns a scheduler. The roots are worked out at each
/// lookup, so the project's own skills follow the session's current trust: the scheduler outlives
/// the call that created it.
struct SessionSkills {
    scope: TaskScope,
    extra: Vec<PathBuf>,
}

impl SkillResolver for SessionSkills {
    fn resolve(&self, name: &str) -> Option<String> {
        let roots = skill_roots(
            self.scope.cwd(),
            self.scope.project_trusted(),
            &self.extra,
            &maho_skills::RootResolver::default(),
            &maho_skills::NoticeContext::diagnostic(),
        );
        DirSkillResolver { roots }.resolve(name)
    }
}

fn spawn_heartbeat(scheduler: &Arc<WorkflowScheduler>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let weak: Weak<WorkflowScheduler> = Arc::downgrade(scheduler);
    let every = Duration::from_millis(scheduler.settings().heartbeat_ms.max(1));
    runtime.spawn(async move {
        let mut interval = tokio::time::interval(every);
        interval.tick().await;
        loop {
            interval.tick().await;
            let Some(scheduler) = weak.upgrade() else {
                return;
            };
            if scheduler.is_stopped() {
                return;
            }
            scheduler.heartbeat();
        }
    });
}

impl WorkflowAddon {
    /// The scheduler of the calling session's task state directory; created on first use, which
    /// also recovers the session's orphaned runs and starts the retention sweep.
    pub fn scheduler(&self, scope: &TaskScope) -> Arc<WorkflowScheduler> {
        let root = scope.manager().state().root.clone();
        let mut map = lock(&SCHEDULERS);
        let map = map.get_or_insert_with(HashMap::new);
        if let Some(existing) = map.get(&root) {
            return Arc::clone(existing);
        }
        let scheduler = WorkflowScheduler::new(SchedulerOptions {
            store: WorkflowStore::in_state_dir(&root),
            settings: DagSettings::from_view(Some(scope.view())),
            executor: Arc::new(TaskExecutor::new(scope.clone())),
            skills: Arc::new(SessionSkills {
                scope: scope.clone(),
                extra: self.skill_roots.clone(),
            }),
            retry_base: Duration::from_secs(1),
        });
        map.insert(root, Arc::clone(&scheduler));
        scheduler.recover(scope.session_id());
        spawn_heartbeat(&scheduler);
        let sweeper = Arc::clone(&scheduler);
        let sweep = move || {
            let (_, failures) = sweeper.sweep();
            for failure in failures {
                maho_ext_api::diagnostic(&format!("workflow retention: {failure}"));
            }
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            // Fire and forget: dropping the handle detaches the sweep.
            drop(runtime.spawn_blocking(sweep));
        } else {
            let _ = std::thread::Builder::new()
                .name("workflow-retention".into())
                .spawn(sweep);
        }
        scheduler
    }
}

fn caller(scope: &TaskScope) -> Caller {
    Caller::new(scope.session_id()).with_parent_model(scope.parent_model().map(str::to_owned))
}

impl TaskAddon for WorkflowAddon {
    /// A held session pauses its active runs; the release resumes the runs the hold paused
    /// (task-integration.md §6). Without a scheduler this process drives no run of the session.
    fn session_hold(&self, scope: &TaskScope, change: HoldChange) {
        let Some(scheduler) = existing_scheduler(&scope.manager().state().root) else {
            return;
        };
        let caller = caller(scope);
        match change {
            HoldChange::Paused => {
                scheduler.hold_pause(&caller);
            }
            HoldChange::Released => {
                scheduler.hold_release(&caller);
            }
        }
    }

    fn tools(&self) -> Vec<AddonTool> {
        let addon = self.clone();
        let handler: maho_task::AddonHandler =
            Arc::new(move |scope: TaskScope, params: Value, _cancel| {
                let addon = addon.clone();
                Box::pin(async move {
                    let scheduler = addon.scheduler(&scope);
                    // Workflow notices stay follow-ups (task-integration.md §4).
                    let notifier = scope.notifier_as(DeliverAs::FollowUp);
                    let outcome = tool::run(&scheduler, &caller(&scope), &params, notifier).await;
                    Ok::<ToolResult, maho_ext_api::ToolError>(ToolResult {
                        content: vec![ToolContent::text(outcome.text)],
                        details: Some(outcome.details),
                        structured_content: None,
                        is_error: outcome.is_error.then_some(true),
                    })
                })
            });
        vec![AddonTool {
            name: TOOL_NAME.to_owned(),
            label: "Workflow".to_owned(),
            description: tool::DESCRIPTION.to_owned(),
            parameters: tool::parameters(),
            handler,
        }]
    }

    /// `omo.dag.*` for external clients (task-integration.md §17.3).
    fn rpc_methods(&self) -> Vec<AddonRpcMethod> {
        type Method = fn(&Arc<WorkflowScheduler>, &str, &Value, crate::rpc::Emitter) -> Value;
        let methods: [(&str, Method); 4] = [
            (crate::rpc::DAG_LIST, |scheduler, session, data, _| {
                crate::rpc::list(scheduler, session, data)
            }),
            (crate::rpc::DAG_SNAPSHOT, |scheduler, session, data, _| {
                crate::rpc::snapshot(scheduler, session, data)
            }),
            (crate::rpc::DAG_HISTORY, |scheduler, session, data, _| {
                crate::rpc::history(scheduler, session, data)
            }),
            (crate::rpc::DAG_SUBSCRIBE, crate::rpc::subscribe),
        ];
        methods
            .into_iter()
            .map(|(name, method)| {
                let addon = self.clone();
                let handler: AddonRpcHandler = Arc::new(move |scope, data, emit| {
                    let answer = match scope {
                        Some(scope) => {
                            let scheduler = addon.scheduler(&scope);
                            method(&scheduler, scope.session_id(), &data, emit)
                        }
                        None => crate::rpc::error(
                            "unavailable",
                            "no session with delegation tools is attached",
                        ),
                    };
                    Box::pin(async move { answer })
                });
                AddonRpcMethod {
                    name: name.to_owned(),
                    handler,
                }
            })
            .collect()
    }

    fn commands(&self) -> Vec<AddonCommand> {
        let addon = self.clone();
        vec![AddonCommand {
            name: "dag".to_owned(),
            description: "Show this session's workflow runs, or one run's waves (/dag <run id>)"
                .to_owned(),
            handler: Arc::new(move |scope, raw| {
                let scheduler = addon.scheduler(&scope);
                let output = dag::render(&scheduler, &caller(&scope), &raw);
                if output.warning {
                    format!("Warning: {}", output.text)
                } else {
                    output.text
                }
            }),
        }]
    }

    fn register(&self, api: &mut maho_ext_api::ExtensionApi, scope: &TaskScope) {
        maho_task::activity::register_activity(
            api,
            maho_task::activity::DAG_STATUS_KEY,
            maho_task::activity::DAG_WAKE_SOURCE,
            Arc::new(crate::activity::DagActivity::new(scope.clone())),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(error: Option<&str>, exit_code: Option<i32>) -> TaskRecord {
        serde_json::from_value(json!({
            "id": "t", "agent": "task", "description": "d", "status": "failed",
            "model_source": "parent", "session_id": "s", "cwd": "/", "background": true,
            "error": error, "exit_code": exit_code, "runs": 1, "started_at_ms": 1,
        }))
        .expect("record")
    }

    #[test]
    fn outcome_of_failed_runs() {
        // An error with an exit code (e.g. a credential remedy line) is the child's own failure.
        assert_eq!(
            outcome_of(&failed(Some("Credentials missing"), Some(1)), String::new()),
            ChildOutcome::Failed {
                message: "Credentials missing".into(),
                infrastructure: false
            }
        );
        // An error without one (spawn or wait error) is the host's problem.
        assert_eq!(
            outcome_of(&failed(Some("spawn failed"), None), String::new()),
            ChildOutcome::Failed {
                message: "spawn failed".into(),
                infrastructure: true
            }
        );
        assert_eq!(
            outcome_of(&failed(None, Some(3)), String::new()),
            ChildOutcome::Failed {
                message: "the child exited with code 3".into(),
                infrastructure: false
            }
        );
        let mut done = failed(None, Some(0));
        done.status = TaskStatus::Completed;
        assert_eq!(
            outcome_of(&done, "out".into()),
            ChildOutcome::Completed {
                output: "out".into()
            }
        );
    }

    struct IdleRunner;

    impl maho_task::TaskRunner for IdleRunner {
        fn run<'a>(
            &'a self,
            _spec: &'a maho_task::RunSpec,
            _cancel: maho_task::CancelToken,
            _on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
        ) -> maho_task::runner::BoxFuture<'a, maho_task::RunOutcome> {
            Box::pin(async { maho_task::RunOutcome::default() })
        }
    }

    /// A node's `load_skills` finds the project's own skill only while its session trusts the
    /// project; an untrusted project's skill neither loads nor shadows the user's.
    #[test]
    fn a_nodes_project_skills_follow_the_trust_of_its_session() {
        let dir = tempfile::tempdir().expect("tmp");
        let cwd = dir.path().join("work");
        let user_skills = dir.path().join("user-skills");
        for (root, body) in [
            (cwd.join(".omo/skills"), "PROJECT"),
            (user_skills.clone(), "USER"),
        ] {
            std::fs::create_dir_all(root.join("s")).expect("skill dir");
            std::fs::write(
                root.join("s/SKILL.md"),
                format!("---\nname: s\n---\n{body}"),
            )
            .expect("skill");
        }
        let scope = TaskScope::detached(
            maho_task::TaskExtension {
                agent_dir: None,
                runner: Arc::new(IdleRunner),
                available_models: Arc::new(Vec::<String>::new),
                isolation: None,
                observers: Vec::new(),
                hooks: Default::default(),
                addons: Vec::new(),
            },
            cwd,
            "S",
            json!({}),
        );
        let skills = SessionSkills {
            scope: scope.clone(),
            extra: vec![user_skills],
        };
        // Untrusted, the user's skill of that name is the one that loads.
        assert_eq!(skills.resolve("s").as_deref(), Some("USER"));
        // Trusted, the project's own skill comes first.
        scope.set_project_trusted(true);
        assert_eq!(skills.resolve("s").as_deref(), Some("PROJECT"));
        // The scheduler outlives the call that created it: a later change of trust applies.
        scope.set_project_trusted(false);
        assert_eq!(skills.resolve("s").as_deref(), Some("USER"));
    }
}
