//! Team updates of a lead session, driven through the addon's own session events: refused updates,
//! a restart of the lead and a print run. Every wait is on an exact signal with a bounded timeout.
use maho_ext_api::*;
use maho_lsp::hooks::HookChain;
use maho_task::activity::{WAKE_SOURCE_STATE_EVENT, WAKE_SOURCE_STATE_REQUEST};
use maho_task::record::{default_state_root, now_ms};
use maho_task::runner::BoxFuture;
use maho_task::{
    CancelToken, HoldChange, Lineage, RunOutcome, RunSpec, StateDir, TaskAddon, TaskExtension,
    TaskRecord, TaskRunner, TaskScope,
};
use maho_team::tools::TEAM_WAKE_SOURCE;
use maho_team::{TeamAddon, UPDATE_MESSAGE_TYPE};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Semaphore, mpsc};

const LIMIT: Duration = Duration::from_secs(10);

/// Runs whose prompt contains `hold` wait for a permit.
struct GateRunner(Semaphore);

impl GateRunner {
    fn closed() -> Arc<Self> {
        Arc::new(Self(Semaphore::new(0)))
    }
}

impl TaskRunner for GateRunner {
    fn run<'a>(
        &'a self,
        spec: &'a RunSpec,
        _cancel: CancelToken,
        on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
    ) -> BoxFuture<'a, RunOutcome> {
        Box::pin(async move {
            on_start(None);
            if spec.prompt.contains("hold") {
                self.0.acquire().await.expect("open gate").forget();
            }
            std::fs::write(&spec.output_path, format!("result of {}", spec.task_id))
                .expect("output");
            RunOutcome {
                exit_code: Some(0),
                ..RunOutcome::default()
            }
        })
    }
}

fn text_of(content: &[ToolContent]) -> String {
    content
        .iter()
        .map(|content| match content {
            ToolContent::Text { text, .. } => text.clone(),
            _ => String::new(),
        })
        .collect()
}

/// Passes every update to the test, which settles its receipt.
struct Sink(mpsc::UnboundedSender<(String, MessageDeliveryReceipt)>);

impl ExtensionActions for Sink {
    fn send_message(
        &self,
        _: CustomMessage,
        _: SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Err(ExtensionFailure::new("team updates need a receipt"))
    }
    fn send_message_with_receipt(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<MessageDeliveryReceipt, ExtensionFailure> {
        assert_eq!(message.custom_type, UPDATE_MESSAGE_TYPE);
        assert!(options.trigger_turn);
        assert_eq!(options.deliver_as, Some(DeliverAs::Steer));
        let receipt = MessageDeliveryReceipt::pending();
        let _ = self.0.send((text_of(&message.content), receipt.clone()));
        Ok(receipt)
    }
    fn send_user_message(
        &self,
        _: UserMessageContent,
        _: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn append_entry(&self, _: &str, _: Option<Value>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        Ok(Vec::new())
    }
}

struct Session(String);

impl ToolSessionManager for Session {
    fn session_id(&self) -> &str {
        &self.0
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}

impl SessionManager for Session {
    fn get_entries(&self) -> Vec<SessionEntry> {
        Vec::new()
    }
    fn get_branch(&self) -> Vec<SessionEntry> {
        Vec::new()
    }
    fn get_leaf_id(&self) -> Option<String> {
        None
    }
    fn get_session_name(&self) -> Option<String> {
        None
    }
}

struct Registry;

impl ModelRegistry for Registry {
    fn get_all(&self) -> Vec<Model> {
        Vec::new()
    }
    fn get_available(&self) -> Vec<Model> {
        Vec::new()
    }
    fn find(&self, _: &str, _: &str) -> Option<Model> {
        None
    }
    fn has_configured_auth(&self, _: &Model) -> bool {
        false
    }
    fn get_api_key_for_provider<'a>(&'a self, _: &'a str) -> ExtensionFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}

struct Ui;

impl ExtensionUi for Ui {
    fn select<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn confirm<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn input<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn notify(&self, _: &str, _: NotificationType) {}
    fn set_status(&self, _: &str, _: Option<&str>) {}
    fn set_widget(&self, _: &str, _: Option<WidgetContent>, _: ExtensionWidgetOptions) {}
    fn set_header(&self, _: Option<ComponentFactory>) {}
    fn set_footer(&self, _: Option<ComponentFactory>) {}
    fn set_title(&self, _: &str) {}
    fn paste_to_editor(&self, _: &str) {}
    fn set_editor_text(&self, _: &str) {}
    fn get_editor_text(&self) -> String {
        String::new()
    }
    fn custom(&self, _: ComponentFactory, _: CustomUiOptions) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Err("UI unavailable".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

fn context(session: &str, cwd: &Path) -> ExtensionContext {
    ExtensionContext {
        ui: Arc::new(Ui),
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: cwd.to_path_buf(),
        agent_dir: cwd.to_path_buf(),
        session_manager: Arc::new(Session(session.to_owned())),
        model_registry: Arc::new(Registry),
        model: None,
        thinking_level: None,
        service_tier: None,
        effective_service_tier: None,
        scoped_models: Vec::new(),
        goal_store_file: None,
        loaded_extension_paths: Vec::new(),
        signal: None,
        steering_signal: None,
        is_idle_fn: Arc::new(|| true),
        wait_for_idle_fn: Arc::new(|| Box::pin(async {})),
        is_project_trusted_fn: Arc::new(|| true),
        is_compacting_fn: Arc::new(|| false),
        get_system_prompt_fn: Arc::new(String::new),
        get_system_prompt_options_fn: Arc::new(BuildSystemPromptOptions::default),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}

/// A started lead session: what the addon registered in it, and what reached it.
struct Lead {
    api: ExtensionApi,
    ctx: ExtensionContext,
    scope: TaskScope,
    sent: mpsc::UnboundedReceiver<(String, MessageDeliveryReceipt)>,
    /// Each published `awaitedCount` of the session's teams.
    counts: mpsc::UnboundedReceiver<Option<u64>>,
    _counting: BusSubscription,
}

impl Lead {
    /// Starts `session`, whose state is below `agent_dir`. Sessions are attached process-wide, so
    /// every test uses its own.
    async fn start(
        agent_dir: &Path,
        session: &str,
        runner: &Arc<GateRunner>,
        view: Value,
        reason: SessionReason,
    ) -> Self {
        let (sink, sent) = mpsc::unbounded_channel();
        let runtime = ExtensionRuntime::default();
        runtime.bind(Arc::new(Sink(sink)));
        let mut api = ExtensionApi::new(
            LoadedExtension::new("task", agent_dir.to_path_buf(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            runtime,
        );
        let (count, counts) = mpsc::unbounded_channel();
        let counting = api.events.on(
            WAKE_SOURCE_STATE_EVENT,
            Arc::new(move |state: &Value| {
                if state["source"] == TEAM_WAKE_SOURCE {
                    let _ = count.send(state["awaitedCount"].as_u64());
                }
            }),
        );
        let scope = TaskScope::detached_in(
            TaskExtension {
                agent_dir: Some(agent_dir.to_path_buf()),
                runner: Arc::clone(runner) as Arc<dyn TaskRunner>,
                available_models: Arc::new(Vec::<String>::new),
                isolation: None,
                observers: Vec::new(),
                hooks: HookChain::default(),
                addons: Vec::new(),
            },
            agent_dir.to_path_buf(),
            session,
            view,
            Lineage::default(),
        );
        TeamAddon::default().register(&mut api, &scope);
        // The task extension does this in its own session start handler, which runs first.
        scope.manager().recover(session);
        let lead = Self {
            api,
            ctx: context(session, agent_dir),
            scope,
            sent,
            counts,
            _counting: counting,
        };
        lead.emit(ExtensionEvent::SessionStart(SessionStartEvent {
            sizes_only: false,
            reason,
            initial_model_provenance: None,
            previous_session_file: None,
            attended: None,
        }))
        .await;
        lead
    }

    async fn emit(&self, mut event: ExtensionEvent) {
        for handler in &self.api.registered.handlers[&event.kind()] {
            handler(&mut event, &self.ctx).await.expect("handler");
        }
    }

    async fn agent_end(&self) {
        self.emit(ExtensionEvent::AgentEnd {
            messages: Vec::new(),
            aborted: None,
            will_retry: None,
            abort_source: None,
        })
        .await;
    }

    async fn call(&self, name: &str, params: Value) -> String {
        let tool = TeamAddon::default()
            .tools()
            .into_iter()
            .find(|tool| tool.name == name)
            .expect("tool");
        let result = (tool.handler)(self.scope.clone(), params, CancelToken::default())
            .await
            .expect("tool result");
        text_of(&result.content)
    }

    /// Receives the next updates, whose texts start with `expected`; returns their receipts.
    async fn updates(&mut self, expected: &[&str]) -> Vec<MessageDeliveryReceipt> {
        let mut receipts = Vec::new();
        for start in expected {
            let (text, receipt) = tokio::time::timeout(LIMIT, self.sent.recv())
                .await
                .unwrap_or_else(|_| panic!("no update in time: {start}"))
                .expect("an open session");
            assert!(text.starts_with(*start), "expected {start}, got {text}");
            receipts.push(receipt);
        }
        receipts
    }

    /// The `awaitedCount` of the session's teams: how many it still hears from.
    fn awaited(&mut self) -> Option<u64> {
        self.api.events.emit(WAKE_SOURCE_STATE_REQUEST, &json!({}));
        std::iter::from_fn(|| self.counts.try_recv().ok())
            .last()
            .expect("an answer")
    }

    /// Waits until `count` is published without being asked for.
    async fn published(&mut self, count: u64) {
        tokio::time::timeout(LIMIT, async {
            while self.counts.recv().await.expect("an open bus") != Some(count) {}
        })
        .await
        .unwrap_or_else(|_| panic!("awaitedCount {count} was not published"));
    }
}

/// A refused update goes out again when a run of the lead ends, except for a result `team_wait`
/// returned since. One that is still on its way is not sent twice.
#[tokio::test]
async fn a_refused_update_is_sent_again_when_a_run_of_the_lead_ends() {
    let dir = tempfile::tempdir().expect("tmp");
    let runner = GateRunner::closed();
    let mut lead = Lead::start(
        dir.path(),
        "refusing-lead",
        &runner,
        json!({}),
        SessionReason::Startup,
    )
    .await;
    lead.call(
        "team_create",
        json!({"name": "crew", "members": [
            {"name": "a", "task": "quick"},
            {"name": "b", "task": "hold"},
        ]}),
    )
    .await;
    let mut receipts = lead
        .updates(&["[team crew] a completed (task crew-a, run 1)"])
        .await;
    lead.agent_end().await;
    runner.0.add_permits(1);
    let rest = [
        "[team crew] b completed (task crew-b, run 1)",
        "[team crew] all 2 members finished (2 succeeded, 0 failed)",
    ];
    receipts.extend(lead.updates(&rest).await);
    for receipt in &receipts {
        receipt.resolve_failed("the session is switching");
    }

    let collected = lead
        .call("team_wait", json!({"team": "crew", "members": ["a"]}))
        .await;
    assert!(collected.contains("result of crew-a"), "{collected}");
    lead.agent_end().await;
    let receipts = lead.updates(&rest).await;
    assert_eq!(lead.awaited(), Some(1));
    for receipt in &receipts {
        receipt.resolve_delivered();
    }
    assert_eq!(lead.awaited(), Some(0), "nothing is left to send");
}

/// `awaitedCount`: a print run (`mhc -p`) stays up until the lead has the last update, also between
/// two members and while no member runs any more, but not while the session is held.
#[tokio::test]
async fn a_print_run_stays_up_until_the_last_update_is_recorded() {
    let dir = tempfile::tempdir().expect("tmp");
    let mut lead = Lead::start(
        dir.path(),
        "printing-lead",
        &GateRunner::closed(),
        json!({"task": {"team": {"max_parallel_members": 1}}}),
        SessionReason::Startup,
    )
    .await;
    assert_eq!(lead.awaited(), Some(0));
    lead.call(
        "team_create",
        json!({"name": "crew", "members": [
            {"name": "a", "task": "quick"},
            {"name": "b", "task": "quick"},
        ]}),
    )
    .await;
    let mut receipts = Vec::new();
    for update in [
        "[team crew] a completed",
        "[team crew] b completed",
        "[team crew] all 2 members finished",
    ] {
        receipts.extend(lead.updates(&[update]).await);
        assert_eq!(lead.awaited(), Some(1), "{update}");
    }
    let manager = lead.scope.manager();
    manager.hold(1);
    TeamAddon::default().session_hold(&lead.scope, HoldChange::Paused);
    lead.published(0).await;
    assert!(manager.release(1));
    TeamAddon::default().session_hold(&lead.scope, HoldChange::Released);
    lead.published(1).await;
    for receipt in &receipts {
        receipt.resolve_delivered();
    }
    lead.published(0).await;
}

/// Writes the record of task `id` as an ended lead process of `session` left it.
fn left_behind(state: &StateDir, session: &str, id: &str, status: &str, pid: Option<u32>) {
    let record: TaskRecord = serde_json::from_value(json!({
        "id": id, "agent": "task", "description": id, "status": status,
        "model_source": "parent", "session_id": format!("{id}-child"), "cwd": "/",
        "background": true, "quiet": true, "pid": pid, "pid_started_at_ms": now_ms(),
        "exit_code": null, "error": null, "runs": 1, "started_at_ms": 1,
        "finished_at_ms": null, "owner_session": session,
    }))
    .expect("record");
    state.save(&record).expect("save");
    std::fs::write(state.output_path(id), format!("result of {id}")).expect("output");
}

fn write_team(state: &StateDir, file: &Value) {
    let teams = state.root.join("teams");
    std::fs::create_dir_all(&teams).expect("teams");
    let name = file["name"].as_str().expect("name");
    std::fs::write(teams.join(format!("{name}.json")), file.to_string()).expect("team file");
}

/// A process that recovery takes for the running child `session_id`; it exits when its stdin
/// closes. Its first line says that it has exec'd: before that it has the command line of the test.
#[cfg(unix)]
fn live_child(session_id: &str) -> std::process::Child {
    use std::io::{BufRead, BufReader};
    let mut child = std::process::Command::new("sh")
        .args([
            "-c",
            "echo ready; read line",
            "sh",
            "--session-id",
            session_id,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn sh");
    let mut line = String::new();
    BufReader::new(child.stdout.take().expect("stdout"))
        .read_line(&mut line)
        .expect("ready line");
    assert_eq!(line, "ready\n");
    child
}

/// The lead process ended while its team ran. The next one hears of every member it does not know
/// about yet, follows the one still running, and the process after that hears nothing.
#[cfg(unix)]
#[tokio::test]
async fn a_restarted_lead_hears_once_what_its_team_did_meanwhile() {
    let dir = tempfile::tempdir().expect("tmp");
    let (agent_dir, session) = (dir.path().join("agent"), "restarted-lead");
    let state = StateDir::new(default_state_root(&agent_dir, session));
    let mut child = live_child("crew-live-child");
    left_behind(&state, session, "crew-told", "completed", None);
    left_behind(&state, session, "crew-done", "completed", None);
    left_behind(&state, session, "crew-died", "running", None);
    left_behind(&state, session, "crew-live", "running", Some(child.id()));
    let member = |name: &str, seen_run: u32| {
        let id = format!("crew-{name}");
        json!({"name": name, "summary": name, "task_id": id, "seen_run": seen_run})
    };
    write_team(
        &state,
        &json!({
            "version": 2, "name": "crew", "owner_session": session, "created_at_ms": 1,
            "status": "running",
            "members": [
                member("told", 1),
                member("done", 0),
                member("died", 0),
                member("live", 0),
                {"name": "late", "summary": "late", "task_id": null},
            ],
        }),
    );

    let runner = GateRunner::closed();
    let mut lead = Lead::start(
        &agent_dir,
        session,
        &runner,
        json!({}),
        SessionReason::Resume,
    )
    .await;
    let mut receipts = lead
        .updates(&[
            "[team crew] done completed (task crew-done, run 1)\nresult of crew-done",
            "[team crew] died interrupted (task crew-died, run 1)",
            "[team crew] late was never started",
        ])
        .await;
    drop(child.stdin.take());
    child.wait().expect("child exits");
    receipts.extend(
        lead.updates(&[
            "[team crew] live interrupted (task crew-live, run 1)",
            "[team crew] all 5 members finished (2 succeeded, 3 failed)",
        ])
        .await,
    );
    assert_eq!(lead.awaited(), Some(1));
    for receipt in &receipts {
        receipt.resolve_delivered();
    }
    lead.emit(ExtensionEvent::SessionShutdown(SessionShutdownEvent {
        reason: SessionReason::Quit,
        target_session_file: None,
        signal: None,
    }))
    .await;

    // Teams and task managers are kept per directory: a moved one is loaded as by a new process.
    let moved = dir.path().join("moved");
    std::fs::rename(&agent_dir, &moved).expect("move");
    let mut lead = Lead::start(&moved, session, &runner, json!({}), SessionReason::Resume).await;
    assert_eq!(lead.awaited(), Some(0), "all of it is recorded");
}

/// Files of the previous version do not say what the lead was told: a team that had ended had sent
/// its updates, one that was running is told in full. Only a session that is picked up again gets
/// its teams back.
#[tokio::test]
async fn teams_of_the_previous_version_are_picked_up() {
    let dir = tempfile::tempdir().expect("tmp");
    let session = "upgraded-lead";
    let state = StateDir::new(default_state_root(dir.path(), session));
    for (name, status) in [("ended", "settled"), ("open", "running")] {
        let id = format!("{name}-a");
        left_behind(&state, session, &id, "completed", None);
        write_team(
            &state,
            &json!({
                "version": 1, "name": name, "context": null, "created_at_ms": 1, "status": status,
                "members": [
                    {"name": "a", "summary": "a", "task_id": id, "queue": [], "stopped": false},
                ],
            }),
        );
    }
    let runner = GateRunner::closed();
    for reason in [SessionReason::New, SessionReason::Fork] {
        let mut lead = Lead::start(dir.path(), session, &runner, json!({}), reason).await;
        assert_eq!(lead.awaited(), Some(0), "{reason:?}");
    }
    let mut lead = Lead::start(
        dir.path(),
        session,
        &runner,
        json!({}),
        SessionReason::Startup,
    )
    .await;
    assert_eq!(
        lead.awaited(),
        Some(1),
        "only the running one has something to say"
    );
    lead.updates(&[
        "[team open] a completed (task open-a, run 1)",
        "[team open] all 1 members finished (1 succeeded, 0 failed)",
    ])
    .await;
}
