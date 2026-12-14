//! The two session hooks inside real faux-provider sessions (spec §3.6, §4.7): the hooks are
//! mounted through the extension loader, prompts run through `AgentSession::prompt`, and every
//! wait is on the session's own `agent_settled` events with a bounded timeout.

use maho_ai::providers::faux::{
    FauxAssistantMessageOptions, faux_assistant_message, faux_tool_call,
};
use maho_ai::types::{AssistantMessage, StopReason};
use maho_ext_api::{AgentSessionEvent, EventBus, SourceInfo, ToolDefinition, ToolResult};
use maho_ext_host::loader::NativeExtensionFactory;
use maho_test_support::faux::{FauxResponse, FauxScript};
use maho_test_support::faux_session::{FauxSession, NativeSession};
use maho_ulw_session::plan_state::session_dir;
use maho_ulw_session::{PlanContinuationExtension, UlwLoopExtension, plan_continuation, session};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(20);

fn factory(
    path: &str,
    extension: impl maho_ext_api::Extension + 'static,
) -> NativeExtensionFactory {
    NativeExtensionFactory {
        path: path.into(),
        source_info: SourceInfo::default(),
        extension: Box::new(extension),
    }
}

async fn boot(extension: NativeExtensionFactory, turns: usize) -> NativeSession {
    boot_with(vec![extension], turns).await
}

async fn boot_with(extensions: Vec<NativeExtensionFactory>, turns: usize) -> NativeSession {
    let session = FauxSession::new(FauxScript {
        name: "ulw-session-hooks".into(),
        prompt: "work".into(),
        responses: (0..turns)
            .map(|_| FauxResponse {
                content: "Progress made.".into(),
                stop_reason: "stop".into(),
            })
            .collect(),
    });
    extensions
        .into_iter()
        .fold(session, FauxSession::with_native_extension)
        .run_native_handle()
        .await
        .expect("native faux session")
}

/// Boots a session whose provider plays `responses` in order, so a turn can call a tool.
async fn boot_scripted(
    extensions: Vec<NativeExtensionFactory>,
    responses: Vec<AssistantMessage>,
) -> NativeSession {
    extensions
        .into_iter()
        .fold(
            FauxSession::new(FauxScript {
                name: "ulw-session-hooks".into(),
                prompt: "work".into(),
                responses: Vec::new(),
            }),
            FauxSession::with_native_extension,
        )
        .with_native_responses(responses)
        .run_native_handle()
        .await
        .expect("native faux session")
}

/// `turns` scripted turns that each call the `probe` tool and then answer.
fn tool_turns(turns: usize) -> Vec<AssistantMessage> {
    (0..turns)
        .flat_map(|turn| {
            [
                faux_assistant_message(
                    faux_tool_call(
                        "probe",
                        serde_json::Map::new(),
                        Some(&format!("call-{turn}")),
                    ),
                    FauxAssistantMessageOptions {
                        stop_reason: Some(StopReason::ToolUse),
                        timestamp: Some(0),
                        ..Default::default()
                    },
                ),
                faux_assistant_message(
                    "Progress made.",
                    FauxAssistantMessageOptions {
                        timestamp: Some(0),
                        ..Default::default()
                    },
                ),
            ]
        })
        .collect()
}

/// Sets a boolean flag on the shared extension runtime when the user's input arrives, the way the
/// CLI applies flag values only after every extension has registered.
struct FlagOnInput(&'static str);

impl maho_ext_api::Extension for FlagOnInput {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        let (runtime, name) = (api.runtime.clone(), self.0);
        let handler: maho_ext_api::ExtensionHandler = Arc::new(move |_event, _ctx| {
            runtime.set_flag(name, maho_ext_api::FlagValue::Boolean(true));
            Box::pin(async {
                Ok(maho_ext_api::EventResult::Input(
                    maho_ext_api::InputEventResult::Continue,
                ))
            })
        });
        api.on(maho_ext_api::EventKind::Input, handler);
    }
}

/// The tool the scripted turns of [`tool_turns`] call.
struct Probe;

impl maho_ext_api::Extension for Probe {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        api.register_tool(ToolDefinition::new(
            "probe",
            "fixture probe",
            json!({"type": "object", "properties": {}}),
            Arc::new(move |_| Box::pin(async move { Ok(ToolResult::text("probed")) })),
        ));
    }
}

/// Hands the test the session's event bus, the channel task children and monitors publish how
/// much background work is live on.
#[derive(Clone, Default)]
struct BusProbe(Arc<Mutex<Option<EventBus>>>);

impl BusProbe {
    fn emit(&self, channel: &str, data: &Value) {
        let bus = self.0.lock().expect("bus lock");
        bus.as_ref()
            .expect("the probe registered")
            .emit(channel, data);
    }
}

impl maho_ext_api::Extension for BusProbe {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        *self.0.lock().expect("bus lock") = Some(api.events.clone());
    }
}

/// Counts `agent_settled` events of `handle` from now on.
fn settles(handle: &NativeSession) -> (tokio::sync::watch::Receiver<usize>, impl Sized + use<>) {
    let (sender, receiver) = tokio::sync::watch::channel(0usize);
    let subscription =
        handle
            .agent_session()
            .subscribe(Arc::new(move |event: &AgentSessionEvent| {
                if matches!(event, AgentSessionEvent::AgentSettled) {
                    sender.send_modify(|count| *count += 1);
                }
            }));
    (receiver, subscription)
}

async fn wait_for_settles(receiver: &mut tokio::sync::watch::Receiver<usize>, count: usize) {
    tokio::time::timeout(WAIT, receiver.wait_for(|seen| *seen >= count))
        .await
        .unwrap_or_else(|_| panic!("{count} settled turns within {WAIT:?}"))
        .expect("the session is still alive");
}

fn custom_messages(handle: &NativeSession, custom_type: &str) -> usize {
    handle
        .entries()
        .iter()
        .filter(|entry| entry["type"] == "custom_message" && entry["customType"] == custom_type)
        .count()
}

fn active_plan(cwd: &Path, session_id: &str) {
    let dir = session_dir(cwd, session_id).expect("a usable session id");
    std::fs::create_dir_all(&dir).expect("state dir");
    let plan = json!({
        "version": 1, "revision": 1, "createdAt": "2026-12-01T00:00:00.000Z",
        "codexGoalMode": "aggregate",
        "goals": [{"id": "G001-speed-up", "title": "Speed up", "objective": "Speed up",
            "status": "in_progress", "attempt": 1,
            "successCriteria": [{"id": "C001", "scenario": "s", "userModel": "happy",
                "expectedEvidence": "e", "essential": true, "capturedEvidence": null,
                "status": "pending"}]}]
    });
    std::fs::write(dir.join("goals.json"), format!("{plan:#}\n")).expect("plan");
}

#[tokio::test]
async fn an_open_run_continues_until_the_idle_stop_and_the_session_is_forgotten() {
    // Given the ulw-loop hook mounted in a faux session whose plan has an open story, and a
    // worktree fingerprint that never changes.
    let hook = UlwLoopExtension::default().with_fingerprint(Arc::new(|_| Some(7)));
    let handle = boot(factory("<builtin:ulw-loop>", hook.clone()), 3).await;
    let session_id = handle.agent_session().session_id();
    active_plan(handle.cwd(), &session_id);
    let (mut settled, _subscription) = settles(&handle);
    // When one prompt runs and the agent makes no progress.
    handle
        .prompt("work on the plan".into())
        .await
        .expect("prompt task")
        .expect("prompt");
    wait_for_settles(&mut settled, 3).await;
    // Then two hidden continuations started the second and third turns, and the third idle
    // settle sent nothing.
    assert_eq!(custom_messages(&handle, session::CONTINUATION_TYPE), 2);
    assert_eq!(handle.provider_calls().len(), 3);
    assert!(hook.engine().tracks(&session_id));
    // When the session shuts down.
    handle.close().await;
    // Then nothing is kept for it.
    assert!(!hook.engine().tracks(&session_id));
}

#[tokio::test]
async fn without_a_plan_no_fingerprint_is_computed_and_nothing_continues() {
    // Given the ulw-loop hook with a fingerprint that counts its calls, and no plan.
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let hook = UlwLoopExtension::default().with_fingerprint(Arc::new(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
        None
    }));
    let handle = boot(factory("<builtin:ulw-loop>", hook), 1).await;
    let (mut settled, _subscription) = settles(&handle);
    // When a turn settles.
    handle
        .prompt("hello".into())
        .await
        .expect("prompt task")
        .expect("prompt");
    wait_for_settles(&mut settled, 1).await;
    // Then git was never asked for a fingerprint and no continuation was sent.
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(custom_messages(&handle, session::CONTINUATION_TYPE), 0);
    handle.close().await;
}

#[tokio::test]
async fn a_prompt_directive_reaches_the_plan_and_the_model_sees_the_note() {
    // Given a started plan for this faux session.
    let handle = boot(
        factory("<builtin:ulw-loop>", UlwLoopExtension::default()),
        1,
    )
    .await;
    let session_id = handle.agent_session().session_id();
    let run = |args: &[&str]| -> Value {
        let mut full: Vec<&str> = args.to_vec();
        full.extend(["--session-id", session_id.as_str(), "--json"]);
        let outcome = maho_ulw_loop::run_with(&maho_ulw_loop::Invocation::new(handle.cwd(), &full));
        serde_json::from_str(&outcome.stdout).expect("one JSON document")
    };
    run(&["create-goals", "--brief", "- add retry"]);
    run(&["complete-goals"]);
    let (mut settled, _subscription) = settles(&handle);
    // When the user prompts with an aliased directive.
    let directive = json!({"kind": "add_subgoal", "title": "Docs", "objective": "Write docs",
        "evidence": "asked in the prompt", "rationale": "more scope"});
    handle
        .prompt(format!("ulw-loop steer: {directive}"))
        .await
        .expect("prompt task")
        .expect("prompt");
    wait_for_settles(&mut settled, 1).await;
    // Then the story was added in process and the user message the model got carries the note.
    let goals = run(&["status"])["plan"]["goals"].clone();
    assert!(
        goals
            .as_array()
            .expect("goals")
            .iter()
            .any(|story| story["title"] == "Docs"),
        "{goals}"
    );
    let noted = handle.entries().iter().any(|entry| {
        entry["type"] == "message"
            && entry["message"]["role"] == "user"
            && entry
                .to_string()
                .contains("Steering directives in this message")
    });
    assert!(noted, "the user message carries the directive note");
    handle.close().await;
}

/// Writes the boulder work and the plan of an ulw-execute run with one open row for this session.
fn open_ulw_execute_plan(handle: &NativeSession) {
    let session_id = handle.agent_session().session_id();
    let plan = ".omo/plans/release-prep.md";
    let write = |relative: &str, text: &str| {
        let path = handle.cwd().join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    };
    write(
        ".omo/boulder.json",
        &json!({"schema_version": 2, "active_work_id": "rel-2", "works": {"rel-2": {
            "work_id": "rel-2", "active_plan": plan, "plan_name": "release-prep",
            "session_ids": [format!("senpi:{session_id}")], "status": "active",
            "started_at": "2026-12-01T00:00:00.000Z"}}})
        .to_string(),
    );
    write(
        plan,
        "# Release prep\n\n## TODOs\n\n- [x] 1. bump the version\n- [ ] 2. write the changelog\n",
    );
}

#[tokio::test]
async fn an_unchanged_ulw_execute_plan_is_retried_through_the_budget_after_turns_that_called_tools()
{
    // Given the plan-continuation hook, boulder work for this session with open rows, and
    // scripted turns that each call a tool.
    let handle = boot_scripted(
        vec![
            factory("<test:probe>", Probe),
            factory(
                "<builtin:ulw-execute-continuation>",
                PlanContinuationExtension::default(),
            ),
        ],
        tool_turns(4),
    )
    .await;
    open_ulw_execute_plan(&handle);
    let (mut settled, _subscription) = settles(&handle);
    // When a prompt runs and no checkbox ever changes.
    handle
        .prompt("go".into())
        .await
        .expect("prompt task")
        .expect("prompt");
    wait_for_settles(&mut settled, 4).await;
    // Then the first settle and two retries each started a turn, and the fourth sent nothing.
    assert_eq!(
        custom_messages(&handle, plan_continuation::CONTINUATION_TYPE),
        3
    );
    assert_eq!(handle.provider_calls().len(), 8);
    handle.close().await;
}

#[tokio::test]
async fn an_unchanged_ulw_execute_plan_is_not_retried_after_a_turn_that_called_no_tool() {
    // Given the plan-continuation hook, boulder work with open rows, and scripted turns that
    // only answer.
    let handle = boot(
        factory(
            "<builtin:ulw-execute-continuation>",
            PlanContinuationExtension::default(),
        ),
        4,
    )
    .await;
    open_ulw_execute_plan(&handle);
    let (mut settled, _subscription) = settles(&handle);
    // When a prompt runs and no checkbox ever changes.
    handle
        .prompt("go".into())
        .await
        .expect("prompt task")
        .expect("prompt");
    wait_for_settles(&mut settled, 2).await;
    // Then the first settle started one turn, and the second, after a turn without a tool,
    // sent nothing.
    assert_eq!(
        custom_messages(&handle, plan_continuation::CONTINUATION_TYPE),
        1
    );
    assert_eq!(handle.provider_calls().len(), 2);
    handle.close().await;
}

#[tokio::test]
async fn an_unchanged_ulw_execute_plan_is_not_retried_while_background_work_is_live() {
    // Given the plan-continuation hook, boulder work with open rows, scripted turns that call a
    // tool, and a task child that is still running.
    let bus = BusProbe::default();
    let handle = boot_scripted(
        vec![
            factory("<test:probe>", Probe),
            factory("<test:bus>", bus.clone()),
            factory(
                "<builtin:ulw-execute-continuation>",
                PlanContinuationExtension::default(),
            ),
        ],
        tool_turns(3),
    )
    .await;
    open_ulw_execute_plan(&handle);
    bus.emit(
        "wake_source_state",
        &json!({"source": "senpi-task", "activeCount": 1}),
    );
    let (mut settled, _subscription) = settles(&handle);
    // When a prompt runs and no checkbox ever changes.
    handle
        .prompt("go".into())
        .await
        .expect("prompt task")
        .expect("prompt");
    wait_for_settles(&mut settled, 2).await;
    // Then the first settle started one turn (the plan state was new), and the second sent
    // nothing: the child's result wakes the session.
    assert_eq!(
        custom_messages(&handle, plan_continuation::CONTINUATION_TYPE),
        1
    );
    assert_eq!(handle.provider_calls().len(), 4);
    handle.close().await;
}

#[tokio::test]
async fn a_disable_flag_applied_after_registration_stops_the_continuation() {
    // Given the ulw-loop hook registered while its flag was off, an open plan, and the flag turned
    // on only once the session runs (as the CLI applies flag values after loading).
    let hook = UlwLoopExtension::default().with_fingerprint(Arc::new(|_| None));
    let handle = boot_with(
        vec![
            factory("<test:flag>", FlagOnInput(session::DISABLE_FLAG)),
            factory("<builtin:ulw-loop>", hook.clone()),
        ],
        2,
    )
    .await;
    let session_id = handle.agent_session().session_id();
    active_plan(handle.cwd(), &session_id);
    let (mut settled, _subscription) = settles(&handle);
    // When a prompt runs to its settle.
    handle
        .prompt("work on the plan".into())
        .await
        .expect("prompt task")
        .expect("prompt");
    wait_for_settles(&mut settled, 1).await;
    // Then every handler checked the flag itself and stood down: the hook never took up the
    // session (its handlers finish before the settle event is published), so nothing continues.
    assert!(!hook.engine().tracks(&session_id));
    assert_eq!(custom_messages(&handle, session::CONTINUATION_TYPE), 0);
    handle.close().await;
}
