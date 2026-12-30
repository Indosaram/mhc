use maho_agent::harness::context::BACKGROUND_CONTEXT;
use maho_agent::harness::runtime::harness::{Harness, create_agent_harness};
use maho_agent::harness::runtime::lane::{CommitDecision, LaneCommand};
use maho_agent::harness::session::types::{
    LaneConfiguration, LaneModelRef, Session, SessionMetadata, SessionReader, Write,
};
use maho_agent::harness::session::values::{lane_config, set_value};
use maho_agent::harness::session::{
    MemoryStorage, MemoryStorageOptions, StorageBackedSession, StorageBackedSessionOptions,
};
use maho_ai::types::ModelThinkingLevel;
use std::sync::{Arc, Mutex};

fn seed() -> LaneConfiguration {
    LaneConfiguration {
        model: LaneModelRef {
            provider: "test".into(),
            model_id: "model".into(),
        },
        thinking_level: ModelThinkingLevel::Off,
        active_tool_names: vec![],
    }
}

#[tokio::test]
async fn lane_admission_observes_current_harness_resources() {
    use maho_agent::harness::runtime::lane::AdmissionError;
    use maho_agent::harness::types::{AgentHarnessResources, PromptTemplate, Skill};
    let harness = fixture().await;
    let skill_lane = harness
        .lane("skill", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let template_lane = harness
        .lane("template", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert_eq!(
        skill_lane
            .accept_skill("review", None, None, &BACKGROUND_CONTEXT)
            .await
            .unwrap(),
        Err(AdmissionError::UnknownSkill {
            name: "review".into()
        })
    );
    assert_eq!(
        template_lane
            .accept_prompt_template("fix", vec![], None, &BACKGROUND_CONTEXT)
            .await
            .unwrap(),
        Err(AdmissionError::UnknownTemplate { name: "fix".into() })
    );
    harness
        .set_resources(
            AgentHarnessResources {
                skills: Some(vec![Skill {
                    name: "review".into(),
                    description: "Review".into(),
                    content: "Inspect".into(),
                    file_path: "/skills/review/SKILL.md".into(),
                    disable_model_invocation: None,
                }]),
                prompt_templates: Some(vec![PromptTemplate {
                    name: "fix".into(),
                    description: None,
                    content: "$1".into(),
                }]),
            },
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap();
    harness
        .set_steering_mode(
            maho_agent::types::QueueMode::OneAtATime,
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap();
    skill_lane
        .accept_skill("review", Some("strict".into()), None, &BACKGROUND_CONTEXT)
        .await
        .unwrap()
        .unwrap();
    template_lane
        .accept_prompt_template("fix", vec!["argument".into()], None, &BACKGROUND_CONTEXT)
        .await
        .unwrap()
        .unwrap();
    for lane in [skill_lane, template_lane] {
        let operation = lane.state().operation.unwrap();
        assert_eq!(
            operation.state.operation_scope_of().settings.steering_mode,
            maho_agent::types::QueueMode::OneAtATime
        );
        assert!(matches!(
            operation.meta.intent,
            maho_agent::harness::session::types::OperationIntent::Run { .. }
        ));
        assert!(lane.get_tip_id().unwrap().is_some());
    }
}

#[tokio::test]
async fn resolves_model_from_shared_registry_without_requiring_registration_for_set() {
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert!(lane.get_model().unwrap().is_none());
    let faux =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let model = faux.get_model(None).unwrap();
    lane.set_model(
        LaneModelRef {
            provider: model.provider.clone(),
            model_id: model.id.clone(),
        },
        &BACKGROUND_CONTEXT,
    )
    .await
    .unwrap();
    assert!(lane.get_model().unwrap().is_none());
    harness.models.set_provider(faux.provider);
    assert_eq!(lane.get_model().unwrap().unwrap().id, model.id);
}

#[tokio::test]
async fn pending_assistant_acceptance_is_expected_rejection() {
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let pending = maho_ai::providers::faux::faux_assistant_message(
        "",
        maho_ai::providers::faux::FauxAssistantMessageOptions {
            stop_reason: Some(maho_ai::types::StopReason::Pending),
            ..Default::default()
        },
    );
    let settings = maho_agent::harness::session::types::RunSettings {
        compaction: maho_agent::harness::compaction::compaction::DEFAULT_COMPACTION_SETTINGS,
        steering_mode: maho_agent::types::QueueMode::All,
        follow_up_mode: maho_agent::types::QueueMode::All,
        tool_execution: maho_agent::harness::session::types::ToolExecutionMode::Parallel,
    };
    let result = lane
        .accept_prompt(
            maho_agent::harness::runtime::lane::PromptInput::Messages(vec![
                maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::Assistant(
                    std::sync::Arc::new(pending),
                )),
            ]),
            None,
            settings,
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap();
    assert_eq!(
        result,
        Err(maho_agent::harness::runtime::lane::AdmissionError::PendingAssistant)
    );
    assert!(lane.get_tip_id().unwrap().is_none());
}

async fn gated_lane() -> Result<
    (
        Arc<maho_agent::harness::runtime::lane::Lane>,
        Arc<maho_agent::harness::session::testing::GatingStorage>,
    ),
    maho_agent::harness::session::session::SessionError,
> {
    let storage = Arc::new(maho_agent::harness::session::testing::GatingStorage::new(
        Arc::new(MemoryStorage::new(MemoryStorageOptions::default())),
    ));
    let session = Arc::new(StorageBackedSession::new(
        SessionMetadata {
            id: "gated-lane".into(),
            created_at: 1,
            storage_version: 1,
            cwd: None,
            parent_session_id: None,
            legacy_parent_session_path: None,
            path: None,
        },
        storage.clone(),
        StorageBackedSessionOptions::default(),
    ));
    session.attach();
    let harness = create_agent_harness(session, seed(), &BACKGROUND_CONTEXT).await?;
    let lane = harness.lane("main", None, &BACKGROUND_CONTEXT).await?;
    storage.arm();
    Ok((lane, storage))
}

#[tokio::test]
async fn publishes_configuration_memory_only_after_commit() {
    let (lane, storage) = gated_lane().await.unwrap();
    let writer = lane.clone();
    let command = tokio::spawn(async move {
        writer
            .set_thinking_level(ModelThinkingLevel::High, &BACKGROUND_CONTEXT)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), storage.wait_pending(1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        lane.state().configuration.thinking_level,
        ModelThinkingLevel::Off
    );
    storage.next(1).await.unwrap();
    command.await.unwrap().unwrap();
    assert_eq!(
        lane.state().configuration.thinking_level,
        ModelThinkingLevel::High
    );
    assert_eq!(
        lane.session
            .get_value(&lane_config("main"), &BACKGROUND_CONTEXT)
            .await
            .unwrap()
            .unwrap()
            .value["thinkingLevel"],
        "high"
    );
}

#[tokio::test]
async fn preserves_configuration_memory_when_commit_fails() {
    let (lane, storage) = gated_lane().await.unwrap();
    let writer = lane.clone();
    let command = tokio::spawn(async move {
        writer
            .set_thinking_level(ModelThinkingLevel::High, &BACKGROUND_CONTEXT)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), storage.wait_pending(1))
        .await
        .unwrap()
        .unwrap();
    storage.discard();
    assert!(command.await.unwrap().is_err());
    assert_eq!(
        lane.state().configuration.thinking_level,
        ModelThinkingLevel::Off
    );
}

#[tokio::test]
async fn sealing_rejects_new_work_but_admitted_configuration_finishes() {
    let (lane, storage) = gated_lane().await.unwrap();
    let writer = lane.clone();
    let command = tokio::spawn(async move {
        writer
            .set_thinking_level(ModelThinkingLevel::High, &BACKGROUND_CONTEXT)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), storage.wait_pending(1))
        .await
        .unwrap()
        .unwrap();
    lane.seal(maho_agent::harness::session::session::session_invariant_error("sealed"));
    assert!(lane.get_tip_id().is_err());
    assert!(
        lane.set_thinking_level(ModelThinkingLevel::Low, &BACKGROUND_CONTEXT)
            .await
            .is_err()
    );
    storage.next(1).await.unwrap();
    command.await.unwrap().unwrap();
    assert_eq!(
        lane.state().configuration.thinking_level,
        ModelThinkingLevel::High
    );
}

#[tokio::test]
async fn failed_lane_command_faults_harness_and_every_lane() {
    let storage = Arc::new(maho_agent::harness::session::testing::GatingStorage::new(
        Arc::new(MemoryStorage::new(MemoryStorageOptions::default())),
    ));
    let session = Arc::new(StorageBackedSession::new(
        SessionMetadata {
            id: "faulting-lane".into(),
            created_at: 1,
            storage_version: 1,
            cwd: None,
            parent_session_id: None,
            legacy_parent_session_path: None,
            path: None,
        },
        storage.clone(),
        StorageBackedSessionOptions::default(),
    ));
    session.attach();
    let harness = create_agent_harness(session, seed(), &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let main = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let other = harness
        .lane("other", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let faulted = Arc::new(tokio::sync::Notify::new());
    let codes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (notify, sink) = (faulted.clone(), codes.clone());
    let _subscription = harness.events.on(
        "fault",
        Arc::new(move |event, _| {
            if let maho_agent::harness::events::HarnessEventPayload::Fault { code, .. } =
                &event.payload
            {
                sink.lock().unwrap().push(code.clone());
            }
            let notify = notify.clone();
            Box::pin(async move {
                notify.notify_one();
            })
        }),
    );
    storage.arm();
    let writer = main.clone();
    let command = tokio::spawn(async move {
        writer
            .set_thinking_level(ModelThinkingLevel::High, &BACKGROUND_CONTEXT)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), storage.wait_pending(1))
        .await
        .unwrap()
        .unwrap();
    storage.discard();
    let error = command.await.unwrap().unwrap_err();
    assert!(
        error
            .message
            .starts_with("AgentHarness storage or invariant fault"),
        "unexpected error: {error:?}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), faulted.notified())
        .await
        .unwrap();
    assert_eq!(*codes.lock().unwrap(), vec!["harness_fault".to_owned()]);
    assert!(main.faulted());
    assert!(other.faulted());
    assert_eq!(other.get_tip_id().unwrap_err(), error);
    assert_eq!(harness.get_stream_options().unwrap_err(), error);
    assert_eq!(
        harness.lane("late", None, &BACKGROUND_CONTEXT).await.err(),
        Some(error)
    );
}

#[tokio::test]
async fn queued_commands_plan_from_latest_committed_memory() {
    let (lane, storage) = gated_lane().await.unwrap();
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let first_observed = observed.clone();
    let first_lane = lane.clone();
    let first = tokio::spawn(async move {
        first_lane
            .command(
                move |mut state, _| {
                    Box::pin(async move {
                        first_observed
                            .lock()
                            .unwrap()
                            .push(state.configuration.thinking_level);
                        state.configuration.thinking_level = ModelThinkingLevel::High;
                        let value = serde_json::to_value(&state.configuration).unwrap();
                        Ok(LaneCommand::Commit {
                            decision: CommitDecision {
                                writes: vec![Write::Value(set_value(&lane_config("main"), value))],
                                materialize: Arc::new(|_| ()),
                                events: None,
                            },
                            next: Box::new(state),
                        })
                    })
                },
                &BACKGROUND_CONTEXT,
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), storage.wait_pending(1))
        .await
        .unwrap()
        .unwrap();
    let second_observed = observed.clone();
    let second = lane.command(
        move |mut state, _| {
            Box::pin(async move {
                second_observed
                    .lock()
                    .unwrap()
                    .push(state.configuration.thinking_level);
                state.configuration.thinking_level = ModelThinkingLevel::Medium;
                let value = serde_json::to_value(&state.configuration).unwrap();
                Ok(LaneCommand::Commit {
                    decision: CommitDecision {
                        writes: vec![Write::Value(set_value(&lane_config("main"), value))],
                        materialize: Arc::new(|_| ()),
                        events: None,
                    },
                    next: Box::new(state),
                })
            })
        },
        &BACKGROUND_CONTEXT,
    );
    tokio::pin!(second);
    assert!(futures::poll!(second.as_mut()).is_pending());
    assert_eq!(*observed.lock().unwrap(), vec![ModelThinkingLevel::Off]);
    storage.next(1).await.unwrap();
    first.await.unwrap().unwrap();
    let release = storage.next(1);
    let (result, released) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(second, release)
    })
    .await
    .unwrap();
    result.unwrap();
    released.unwrap();
    assert_eq!(
        *observed.lock().unwrap(),
        vec![ModelThinkingLevel::Off, ModelThinkingLevel::High]
    );
    assert_eq!(
        lane.state().configuration.thinking_level,
        ModelThinkingLevel::Medium
    );
}

#[tokio::test]
async fn global_configuration_events_include_previous_and_current_values() {
    let harness = fixture().await;
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let events = seen.clone();
    let _subscription = harness.events.on(
        "config_update",
        Arc::new(move |event, _| {
            let events = events.clone();
            Box::pin(async move {
                events.lock().unwrap().push(event.payload);
            })
        }),
    );
    harness
        .set_stream_options(
            maho_agent::harness::types::AgentHarnessStreamOptions {
                timeout_ms: Some(123),
                ..Default::default()
            },
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap();
    harness
        .set_steering_mode(
            maho_agent::types::QueueMode::OneAtATime,
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap();
    let events = seen.lock().unwrap();
    assert_eq!(events.len(), 2);
    let maho_agent::harness::events::HarnessEventPayload::ConfigUpdate {
        property,
        previous,
        value,
    } = &events[0]
    else {
        panic!("config update");
    };
    assert_eq!(property, "streamOptions");
    assert_eq!(previous, &serde_json::json!({}));
    assert_eq!(value, &serde_json::json!({"timeoutMs":123}));
    let maho_agent::harness::events::HarnessEventPayload::ConfigUpdate {
        property,
        previous,
        value,
    } = &events[1]
    else {
        panic!("config update");
    };
    assert_eq!(property, "steeringMode");
    assert_eq!(previous, "all");
    assert_eq!(value, "one-at-a-time");
}

#[tokio::test]
async fn throwing_hook_handler_emits_hook_handler_error_event() {
    use maho_agent::harness::events::HarnessEventPayload;
    use maho_agent::harness::hooks::{HookInvocation, HookName};
    let harness = fixture().await;
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = seen.clone();
    let _subscription = harness.events.on(
        "handler_error",
        Arc::new(move |event, _| {
            let sink = sink.clone();
            Box::pin(async move {
                sink.lock().unwrap().push(event);
            })
        }),
    );
    let _hook = harness.hooks.on(
        HookName::BeforeRun,
        Arc::new(|_, _| Box::pin(async { Err("hook broke".to_owned()) })),
        None,
    );
    let gate = maho_agent::harness::execution::effect_gate::create_gate().0;
    harness
        .hooks
        .run_with_gate(
            HookName::BeforeRun,
            HookInvocation::new("main", "run"),
            &gate,
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap();
    let events = seen.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].lane.as_deref(), Some("main"));
    let HarnessEventPayload::HandlerError(payload) = &events[0].payload else {
        panic!("handler error");
    };
    assert_eq!(payload.kind, "hook");
    assert_eq!(payload.hook.as_deref(), Some("before_run"));
    assert_eq!(payload.error, "hook broke");
}

fn named_tool(name: &str) -> Arc<maho_agent::harness::types::AgentHarnessTool<()>> {
    Arc::new(maho_agent::harness::types::AgentHarnessTool {
        label: name.into(),
        prepare_arguments: None,
        replay: None,
        tool: maho_ai::types::Tool {
            name: name.into(),
            description: String::new(),
            parameters: serde_json::json!({"type":"object"}),
            output_schema: None,
            freeform: None,
            constrained_sampling: None,
        },
        execute: Arc::new(|_, _, _, _, _, _| Box::pin(async { Err("unused".to_owned()) })),
    })
}

#[tokio::test]
async fn set_tools_replaces_lane_tools_and_emits_config_update() {
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let events = seen.clone();
    let _subscription = harness.events.on(
        "config_update",
        Arc::new(move |event, _| {
            let events = events.clone();
            Box::pin(async move {
                events.lock().unwrap().push(event.payload);
            })
        }),
    );
    assert!(
        harness
            .set_tools(
                vec![named_tool("read"), named_tool("read")],
                &BACKGROUND_CONTEXT
            )
            .await
            .is_err()
    );
    harness
        .set_tools(vec![named_tool("read")], &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert_eq!(
        harness
            .get_tools()
            .unwrap()
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect::<Vec<_>>(),
        vec!["read".to_owned()]
    );
    assert_eq!(
        lane.read_config()
            .tools
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect::<Vec<_>>(),
        vec!["read".to_owned()]
    );
    let events = seen.lock().unwrap();
    assert_eq!(events.len(), 1);
    let maho_agent::harness::events::HarnessEventPayload::ConfigUpdate { property, .. } =
        &events[0]
    else {
        panic!("config update");
    };
    assert_eq!(property, "tools");
}

#[tokio::test]
async fn options_constructor_installs_custom_provider_messages_and_projectors() {
    use maho_agent::harness::agent_harness::AgentHarnessOptions;
    use maho_agent::harness::runtime::harness::create_agent_harness_with_options;
    let session = Arc::new(StorageBackedSession::new(
        SessionMetadata {
            id: "projectors".into(),
            created_at: 1,
            storage_version: 1,
            cwd: None,
            parent_session_id: None,
            legacy_parent_session_path: None,
            path: None,
        },
        Arc::new(MemoryStorage::new(MemoryStorageOptions::default())),
        StorageBackedSessionOptions::default(),
    ));
    session.attach();
    let projector: maho_agent::harness::session::types::EntryProjector =
        Arc::new(|_, _| Box::pin(async { None }));
    let to_provider_messages: maho_agent::harness::runtime::types::ToProviderMessagesFn =
        Arc::new(|_messages, _context| Box::pin(async { Vec::new() }));
    let (harness, _open) = create_agent_harness_with_options(
        AgentHarnessOptions::<()> {
            session,
            models: maho_ai::models::create_models(None),
            model: faux_model(),
            thinking_level: None,
            active_tool_names: None,
            tools: Vec::new(),
            tool_context: None,
            system_prompt: None,
            resources: None,
            stream_options: None,
            retry: None,
            compaction: None,
            steering_mode: None,
            follow_up_mode: None,
            tool_execution: None,
            to_provider_messages: Some(to_provider_messages),
            entry_projectors: Some(std::collections::BTreeMap::from([(
                "note".to_owned(),
                projector,
            )])),
            on_execution_pipeline: None,
        },
        &BACKGROUND_CONTEXT,
    )
    .await
    .expect("options constructor attaches");
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let config = lane.read_config();
    assert!(config.entry_projectors.contains_key("note"));
    let messages = vec![maho_agent::types::AgentMessage::Llm(
        maho_ai::types::Message::User(maho_ai::types::UserMessage {
            details: None,
            content: maho_ai::types::UserContent::Blocks(vec![maho_ai::types::ContentBlock::text(
                "hi",
            )]),
            timestamp: 1,
        }),
    )];
    assert!(
        (config.to_provider_messages)(messages, &BACKGROUND_CONTEXT)
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn drive_completion_preserves_first_settlement_and_wakes_all_observers() {
    use maho_agent::harness::agent_harness::{DriveOptions, DriveOutcome};
    use maho_agent::harness::runtime::lane::Drive;
    let drive = Drive::new(
        &DriveOptions {
            operation_id: "run".into(),
            wait_for_retry: Some(true),
            poll_deferred: Some(true),
        },
        &BACKGROUND_CONTEXT,
    );
    let outcome = DriveOutcome::WaitingRetry {
        operation_id: "run".into(),
        not_before: 10,
    };
    drive.settle(outcome.clone());
    drive.fail("late failure".into());
    let (left, right) = tokio::join!(drive.completion.wait(), drive.completion.wait());
    assert_eq!(left.unwrap(), outcome);
    assert_eq!(right.unwrap(), outcome);
    assert!(drive.wait_for_retry);
    assert_eq!(*drive.deferred_permits.lock().unwrap(), 1);
}

#[tokio::test]
async fn drive_close_aborts_gate_and_rejects_completion() {
    use maho_agent::harness::agent_harness::DriveOptions;
    use maho_agent::harness::runtime::lane::Drive;
    let drive = Drive::new(
        &DriveOptions {
            operation_id: "run".into(),
            wait_for_retry: None,
            poll_deferred: None,
        },
        &BACKGROUND_CONTEXT,
    );
    drive.close_gate("closed".into());
    assert!(drive.close_signal.aborted());
    assert_eq!(drive.completion.wait().await.unwrap_err(), "closed");
}

#[tokio::test]
async fn global_configuration_round_trips_and_rejects_invalid_values() {
    let harness = fixture().await;
    let options = maho_agent::harness::types::AgentHarnessStreamOptions {
        timeout_ms: Some(42),
        ..Default::default()
    };
    harness
        .set_stream_options(options.clone(), &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    harness
        .set_steering_mode(
            maho_agent::types::QueueMode::OneAtATime,
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap();
    harness
        .set_follow_up_mode(
            maho_agent::types::QueueMode::OneAtATime,
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap();
    assert_eq!(harness.get_stream_options().unwrap(), options);
    assert_eq!(
        harness.get_steering_mode().unwrap(),
        maho_agent::types::QueueMode::OneAtATime
    );
    assert_eq!(
        harness.get_follow_up_mode().unwrap(),
        maho_agent::types::QueueMode::OneAtATime
    );
    let mut retry = harness.get_retry_policy().unwrap();
    retry.base_delay_ms = u64::MAX;
    assert!(
        harness
            .set_retry_policy(retry, &BACKGROUND_CONTEXT)
            .await
            .is_err()
    );
    assert_eq!(harness.get_retry_policy().unwrap().base_delay_ms, 1_000);
    let mut compaction = harness.get_compaction_settings().unwrap();
    compaction.reserve_tokens = u64::MAX;
    assert!(
        harness
            .set_compaction_settings(compaction, &BACKGROUND_CONTEXT)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn closes_every_lane_and_rejects_later_acquisition() {
    let harness = fixture().await;
    let main = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let other = harness
        .lane("other", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    harness.close(&BACKGROUND_CONTEXT).await;
    assert!(main.get_tip_id().is_err());
    assert!(other.get_tip_id().is_err());
    assert!(
        harness
            .lane("late", None, &BACKGROUND_CONTEXT)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn replaces_global_resources_without_changing_lane_configuration() {
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let resources = maho_agent::harness::types::AgentHarnessResources {
        prompt_templates: Some(vec![maho_agent::harness::types::PromptTemplate {
            name: "fix".into(),
            description: None,
            content: "$1".into(),
        }]),
        skills: None,
    };
    harness
        .set_resources(resources.clone(), &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert_eq!(harness.get_resources().unwrap(), resources);
    assert_eq!(lane.state().configuration, seed());
}

#[tokio::test]
async fn fault_seals_all_lanes_and_preserves_first_fault() {
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let cause = maho_agent::harness::session::session::session_invariant_error("broken storage");
    let first = harness.fault(cause, &BACKGROUND_CONTEXT);
    let second = harness.fault(
        maho_agent::harness::session::session::session_invariant_error("later"),
        &BACKGROUND_CONTEXT,
    );
    assert_eq!(first, second);
    assert_eq!(lane.get_tip_id().unwrap_err(), first);
    assert!(harness.get_stream_options().is_err());
    harness.close(&BACKGROUND_CONTEXT).await;
    harness.close(&BACKGROUND_CONTEXT).await;
    assert!(
        harness
            .session
            .get_stats(&BACKGROUND_CONTEXT)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn queues_all_input_kinds_without_moving_tip_and_cancels_one() {
    use maho_agent::harness::runtime::lane::{CancelQueuedOutcome, QueuedInput};
    use maho_agent::harness::session::types::InboxItemKind;
    use maho_agent::harness::session::values::pending_entry;
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let steer = lane
        .steer(
            QueuedInput::Text("steer".into()),
            vec![],
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap();
    lane.follow_up(
        QueuedInput::Text("follow".into()),
        vec![],
        &BACKGROUND_CONTEXT,
    )
    .await
    .unwrap();
    lane.next_run(
        QueuedInput::Text("next".into()),
        vec![],
        &BACKGROUND_CONTEXT,
    )
    .await
    .unwrap();
    assert_eq!(
        lane.state()
            .inbox
            .iter()
            .map(|item| item.kind)
            .collect::<Vec<_>>(),
        vec![
            InboxItemKind::Steer,
            InboxItemKind::FollowUp,
            InboxItemKind::NextRun
        ]
    );
    assert_eq!(lane.get_tip_id().unwrap(), None);
    assert_eq!(
        lane.cancel_queued(steer.clone(), &BACKGROUND_CONTEXT)
            .await
            .unwrap(),
        CancelQueuedOutcome::Cancelled
    );
    assert_eq!(
        lane.cancel_queued(steer.clone(), &BACKGROUND_CONTEXT)
            .await
            .unwrap(),
        CancelQueuedOutcome::NotFound
    );
    assert!(
        harness
            .session
            .get_value(&pending_entry(&steer), &BACKGROUND_CONTEXT)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(lane.state().inbox.len(), 2);
}

#[tokio::test]
async fn rejects_empty_queued_text_without_faulting_lane() {
    use maho_agent::harness::runtime::lane::QueuedInput;
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert_eq!(
        lane.steer(
            QueuedInput::Text(String::new()),
            vec![],
            &BACKGROUND_CONTEXT
        )
        .await
        .unwrap_err()
        .message,
        "Queued input must contain text or an image"
    );
    lane.steer(
        QueuedInput::Text("valid".into()),
        vec![],
        &BACKGROUND_CONTEXT,
    )
    .await
    .unwrap();
    assert_eq!(lane.state().inbox.len(), 1);
}

#[tokio::test]
async fn cancelling_committed_entry_reports_already_consumed() {
    use maho_agent::harness::runtime::lane::CancelQueuedOutcome;
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let id = lane
        .append_custom_entry("committed".into(), None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert_eq!(
        lane.cancel_queued(id, &BACKGROUND_CONTEXT).await.unwrap(),
        CancelQueuedOutcome::AlreadyConsumed
    );
}

#[tokio::test]
async fn records_adjustment_usage_without_changing_branch_tip() {
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let usage = maho_ai::types::Usage {
        context_usage: None,
        input: 7,
        total_tokens: 7,
        ..Default::default()
    };
    let id = lane
        .record_usage(
            usage,
            None,
            Some(serde_json::json!({"reason": "external"})),
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap();
    assert!(!id.is_empty());
    assert_eq!(
        harness
            .session
            .get_stats(&BACKGROUND_CONTEXT)
            .await
            .unwrap()
            .usage
            .input,
        7
    );
    assert_eq!(lane.get_tip_id().unwrap(), None);
}

#[tokio::test]
async fn appends_custom_entries_in_a_parent_chain_and_reads_latest() {
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let first = lane
        .append_custom_entry(
            "first".into(),
            Some(serde_json::json!(1)),
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap();
    let second = lane
        .append_custom_entry("second".into(), None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let entries = lane.find_entries(None, &BACKGROUND_CONTEXT).await.unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].id, second);
    assert_eq!(entries[0].parent_id.as_ref(), Some(&first));
    assert_eq!(entries[1].parent_id, None);
    assert_eq!(
        lane.find_entry(None, &BACKGROUND_CONTEXT)
            .await
            .unwrap()
            .unwrap()
            .id,
        second
    );
    assert_eq!(lane.get_tip_id().unwrap(), Some(second));
}

#[tokio::test]
async fn queued_writes_flush_before_idle_append_in_one_parent_chain() {
    use maho_agent::harness::session::types::{InboxItem, InboxItemKind, PendingEntry};
    use maho_agent::harness::session::values::pending_entry;
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    lane.command(
        |mut state, _| {
            Box::pin(async move {
                state.inbox.push(InboxItem {
                    entry_id: "queued".into(),
                    kind: InboxItemKind::Write,
                });
                Ok(LaneCommand::Commit {
                    decision: CommitDecision {
                        writes: vec![Write::Value(set_value(
                            &pending_entry("queued"),
                            serde_json::to_value(PendingEntry::Custom {
                                custom_type: "queued".into(),
                                payload: None,
                            })
                            .unwrap(),
                        ))],
                        materialize: Arc::new(|_| ()),
                        events: None,
                    },
                    next: Box::new(state),
                })
            })
        },
        &BACKGROUND_CONTEXT,
    )
    .await
    .unwrap();
    let id = lane
        .append_custom_entry("new".into(), None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let entries = lane.find_entries(None, &BACKGROUND_CONTEXT).await.unwrap();
    assert_eq!(entries[0].id, id);
    assert_eq!(entries[0].parent_id.as_deref(), Some("queued"));
    assert!(lane.state().inbox.is_empty());
    assert!(
        harness
            .session
            .get_value(&pending_entry("queued"), &BACKGROUND_CONTEXT)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(entries[0].seq, entries[1].seq + 1);
}

async fn fixture() -> Harness {
    let storage = Arc::new(MemoryStorage::new(MemoryStorageOptions {
        now: Some(Arc::new(|| 10)),
    }));
    let session = Arc::new(StorageBackedSession::new(
        SessionMetadata {
            id: "runtime".into(),
            created_at: 1,
            storage_version: 1,
            cwd: None,
            parent_session_id: None,
            legacy_parent_session_path: None,
            path: None,
        },
        storage,
        StorageBackedSessionOptions::default(),
    ));
    session.attach();
    create_agent_harness(session, seed(), &BACKGROUND_CONTEXT)
        .await
        .expect("fresh harness attaches")
}

fn faux_model() -> maho_ai::model::Model {
    maho_ai::providers::faux::faux_provider(Default::default())
        .expect("valid faux provider")
        .get_model(None)
        .expect("faux provider ships a model")
}

#[tokio::test]
async fn options_constructor_seeds_lane_configuration_and_drive_config() {
    use maho_agent::harness::agent_harness::AgentHarnessOptions;
    use maho_agent::harness::runtime::harness::create_agent_harness_with_options;
    use maho_agent::harness::types::{AgentHarnessResources, Skill};
    let storage = Arc::new(MemoryStorage::new(MemoryStorageOptions {
        now: Some(Arc::new(|| 10)),
    }));
    let session = Arc::new(StorageBackedSession::new(
        SessionMetadata {
            id: "options".into(),
            created_at: 1,
            storage_version: 1,
            cwd: None,
            parent_session_id: None,
            legacy_parent_session_path: None,
            path: None,
        },
        storage,
        StorageBackedSessionOptions::default(),
    ));
    session.attach();
    let model = faux_model();
    let (harness, open) = create_agent_harness_with_options(
        AgentHarnessOptions::<()> {
            session,
            models: maho_ai::models::create_models(None),
            model: model.clone(),
            thinking_level: Some(ModelThinkingLevel::High),
            active_tool_names: Some(vec!["read".into()]),
            tools: Vec::new(),
            tool_context: None,
            system_prompt: None,
            resources: Some(AgentHarnessResources {
                skills: Some(vec![Skill {
                    name: "review".into(),
                    description: "Review".into(),
                    content: "Inspect".into(),
                    file_path: "/skills/review/SKILL.md".into(),
                    disable_model_invocation: None,
                }]),
                prompt_templates: None,
            }),
            stream_options: None,
            retry: None,
            compaction: None,
            steering_mode: Some(maho_agent::types::QueueMode::OneAtATime),
            follow_up_mode: None,
            tool_execution: None,
            to_provider_messages: None,
            entry_projectors: None,
            on_execution_pipeline: None,
        },
        &BACKGROUND_CONTEXT,
    )
    .await
    .expect("options constructor attaches");
    assert!(open.is_empty());
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert_eq!(
        lane.state().configuration.thinking_level,
        ModelThinkingLevel::High
    );
    assert_eq!(
        lane.state().configuration.active_tool_names,
        vec!["read".to_owned()]
    );
    assert_eq!(lane.state().configuration.model.provider, model.provider);
    let config = lane.read_config();
    assert_eq!(
        config.steering_mode,
        maho_agent::types::QueueMode::OneAtATime
    );
    assert_eq!(config.resources.skills.as_ref().map(Vec::len), Some(1));
}

#[tokio::test]
async fn drive_reports_mismatch_for_an_unknown_operation() {
    use maho_agent::harness::agent_harness::{DriveOptions, DriveOptionsError};
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let result = lane
        .drive(
            DriveOptions {
                operation_id: "missing".into(),
                wait_for_retry: None,
                poll_deferred: None,
            },
            &BACKGROUND_CONTEXT,
        )
        .await;
    assert!(matches!(result, Err(DriveOptionsError::Mismatch(_))));
}

#[tokio::test]
async fn resume_reports_nothing_to_resume_when_idle() {
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let resumed = lane
        .resume(&BACKGROUND_CONTEXT)
        .await
        .expect("resume does not fault when idle");
    let message = resumed.expect_err("idle lane has nothing to resume");
    assert!(
        message.contains("no active operation to resume"),
        "unexpected message: {message}"
    );
}

#[tokio::test]
async fn concurrent_drive_shares_one_installed_pass() {
    use maho_agent::harness::agent_harness::{DriveOptions, DriveOutcome};
    use maho_agent::harness::runtime::lane::PromptInput;
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let settings = maho_agent::harness::session::types::RunSettings {
        compaction: maho_agent::harness::compaction::compaction::DEFAULT_COMPACTION_SETTINGS,
        steering_mode: maho_agent::types::QueueMode::All,
        follow_up_mode: maho_agent::types::QueueMode::All,
        tool_execution: maho_agent::harness::session::types::ToolExecutionMode::Parallel,
    };
    let admission = lane
        .accept_prompt(
            PromptInput::Text {
                text: "hello".into(),
                images: vec![],
            },
            None,
            settings,
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap()
        .unwrap();
    let options = DriveOptions {
        operation_id: admission.operation_id.clone(),
        wait_for_retry: None,
        poll_deferred: None,
    };
    let first = lane.clone();
    let second = lane.clone();
    let first_options = options.clone();
    let second_options = options.clone();
    let (first_outcome, second_outcome) = tokio::join!(
        async move { first.drive(first_options, &BACKGROUND_CONTEXT).await },
        async move { second.drive(second_options, &BACKGROUND_CONTEXT).await },
    );
    let first_outcome = first_outcome.expect("the installing drive settles");
    let second_outcome = second_outcome.expect("the observing drive settles");
    assert!(matches!(first_outcome, DriveOutcome::Settled { .. }));
    assert!(matches!(second_outcome, DriveOutcome::Settled { .. }));
    assert_eq!(first_outcome, second_outcome);
    assert!(lane.state().operation.is_none());
    lane.wait_for_idle(&BACKGROUND_CONTEXT).await.unwrap();
}

struct FacadeAuth;

impl maho_ai::models::ModelsAuth for FacadeAuth {
    fn resolve<'a>(
        &'a self,
        _: &'a dyn maho_ai::models::Provider,
        _: &'a maho_ai::models::AuthResolutionOverrides,
    ) -> maho_ai::types::BoxFuture<
        'a,
        Result<Option<maho_ai::models::AuthResolution>, maho_ai::models::ModelsError>,
    > {
        Box::pin(async {
            Ok(Some(maho_ai::models::AuthResolution {
                ambient: false,
                auth: maho_ai::models::ProviderAuthResult {
                    api_key: Some("fixture".into()),
                    ..Default::default()
                },
                env: None,
            }))
        })
    }
    fn refresh_credential<'a>(
        &'a self,
        _: &'a dyn maho_ai::models::Provider,
        _: Option<&'a maho_ai::models::Credential>,
        _: &'a maho_ai::utils::abort::AbortSignal,
    ) -> maho_ai::types::BoxFuture<
        'a,
        Result<Option<maho_ai::models::Credential>, maho_ai::models::ModelsError>,
    > {
        Box::pin(async { Ok(None) })
    }
}

async fn facade_lane() -> (
    Arc<maho_agent::harness::runtime::lane::Lane>,
    maho_ai::providers::faux::FauxProviderHandle,
) {
    facade_lane_with_faux(Default::default()).await
}

fn lane_run_settings() -> maho_agent::harness::session::types::RunSettings {
    maho_agent::harness::session::types::RunSettings {
        compaction: maho_agent::harness::compaction::compaction::DEFAULT_COMPACTION_SETTINGS,
        steering_mode: maho_agent::types::QueueMode::All,
        follow_up_mode: maho_agent::types::QueueMode::All,
        tool_execution: maho_agent::harness::session::types::ToolExecutionMode::Parallel,
    }
}

async fn facade_lane_with_faux(
    options: maho_ai::providers::faux::RegisterFauxProviderOptions,
) -> (
    Arc<maho_agent::harness::runtime::lane::Lane>,
    maho_ai::providers::faux::FauxProviderHandle,
) {
    use maho_agent::harness::session::types::{LaneConfiguration, LaneModelRef};
    let faux = maho_ai::providers::faux::faux_provider(options).expect("valid faux provider");
    let model = faux.get_model(None).expect("faux provider ships a model");
    let models = maho_ai::models::create_models(Some(maho_ai::models::CreateModelsOptions {
        auth: Some(Arc::new(FacadeAuth)),
        ..Default::default()
    }));
    models.set_provider(faux.provider.clone());
    let session = Arc::new(StorageBackedSession::new(
        SessionMetadata {
            id: "facade".into(),
            created_at: 1,
            storage_version: 1,
            cwd: None,
            parent_session_id: None,
            legacy_parent_session_path: None,
            path: None,
        },
        Arc::new(MemoryStorage::new(MemoryStorageOptions {
            now: Some(Arc::new(|| 10)),
        })),
        StorageBackedSessionOptions::default(),
    ));
    session.attach();
    let configuration = LaneConfiguration {
        model: LaneModelRef {
            provider: model.provider.clone(),
            model_id: model.id.clone(),
        },
        thinking_level: ModelThinkingLevel::Off,
        active_tool_names: vec![],
    };
    let state = maho_agent::harness::runtime::types::LaneState {
        tip_id: None,
        configuration,
        inbox: vec![],
        last_operation_id: None,
        operation: None,
    };
    let mut lane = maho_agent::harness::runtime::lane::Lane::new(
        "main".into(),
        session,
        state,
        maho_agent::harness::events::HarnessEventBus::new(),
    );
    lane.models = models;
    let lane = Arc::new(lane);
    lane.install_self();
    (lane, faux)
}

#[tokio::test]
async fn prompt_settles_through_the_public_facade() {
    use maho_agent::harness::runtime::lane::{PromptInput, RunOutcome};
    use maho_agent::harness::session::types::TerminalStatus;
    let (lane, faux) = facade_lane().await;
    faux.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("answer", Default::default()).into(),
    ]);
    let outcome = lane
        .prompt(
            PromptInput::Text {
                text: "hello".into(),
                images: vec![],
            },
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("prompt does not fault")
        .expect("prompt admits");
    let RunOutcome::Settled(record) = outcome else {
        panic!("expected a settled run")
    };
    assert_eq!(record.status, TerminalStatus::Completed);
    assert!(lane.state().operation.is_none());
}

#[tokio::test]
async fn compact_composes_admission_with_drive() {
    use maho_agent::harness::session::types::TerminalStatus;
    let (lane, faux) = facade_lane().await;
    lane.append_message(
        maho_agent::types::AgentMessage::from(maho_ai::types::Message::User(
            maho_ai::types::UserMessage {
                details: None,
                content: maho_ai::types::UserContent::Text("history".into()),
                timestamp: 1,
            },
        )),
        &BACKGROUND_CONTEXT,
    )
    .await
    .expect("append history");
    faux.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("summary", Default::default()).into(),
    ]);
    let outcome = lane
        .compact(None, &BACKGROUND_CONTEXT)
        .await
        .expect("compact does not fault")
        .expect("compact admits");
    assert_eq!(outcome.compaction.status, TerminalStatus::Completed);
    assert!(lane.state().operation.is_none());
}

#[tokio::test]
async fn abort_reports_no_active_operation_when_idle() {
    use maho_agent::harness::runtime::lane::AbortError;
    let (lane, _faux) = facade_lane().await;
    let outcome = lane
        .abort(&BACKGROUND_CONTEXT)
        .await
        .expect("abort does not fault")
        .expect_err("idle lane has no operation");
    assert!(matches!(outcome, AbortError::NoActiveOperation { .. }));
}

#[tokio::test]
async fn reads_and_replaces_configuration_from_owned_state() {
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    lane.set_model(
        LaneModelRef {
            provider: "test".into(),
            model_id: "updated".into(),
        },
        &BACKGROUND_CONTEXT,
    )
    .await
    .unwrap();
    lane.set_thinking_level(ModelThinkingLevel::High, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    lane.set_active_tools(vec!["read".into()], &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert_eq!(lane.get_thinking_level().unwrap(), ModelThinkingLevel::High);
    assert_eq!(lane.get_active_tools().unwrap(), vec!["read"]);
    let stored = harness
        .session
        .get_value(&lane_config("main"), &BACKGROUND_CONTEXT)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.value,
        serde_json::json!({ "model": { "provider": "test", "modelId": "updated" }, "thinkingLevel": "high", "activeToolNames": ["read"] })
    );
    harness.close(&BACKGROUND_CONTEXT).await;
}

#[tokio::test]
async fn derives_concurrent_configuration_updates_from_latest_state() {
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let (model, thinking) = tokio::join!(
        lane.set_model(
            LaneModelRef {
                provider: "test".into(),
                model_id: "updated".into()
            },
            &BACKGROUND_CONTEXT
        ),
        lane.set_thinking_level(ModelThinkingLevel::High, &BACKGROUND_CONTEXT)
    );
    model.unwrap();
    thinking.unwrap();
    assert_eq!(lane.state().configuration.model.model_id, "updated");
    assert_eq!(
        lane.state().configuration.thinking_level,
        ModelThinkingLevel::High
    );
}

#[tokio::test]
async fn returns_future_value_without_holding_session_line() {
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let (send, receive) = tokio::sync::oneshot::channel::<()>();
    let pending = lane
        .command(
            move |_, _| Box::pin(async move { Ok(LaneCommand::Return { result: receive }) }),
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap();
    lane.set_thinking_level(ModelThinkingLevel::High, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert_eq!(lane.get_thinking_level().unwrap(), ModelThinkingLevel::High);
    send.send(()).unwrap();
    pending.await.unwrap();
}

#[tokio::test]
async fn expected_rejection_does_not_fault_lane() {
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let result = lane
        .command::<(), _>(
            |_, _| {
                Box::pin(async {
                    Ok(LaneCommand::Reject {
                        error: "declined".into(),
                    })
                })
            },
            &BACKGROUND_CONTEXT,
        )
        .await;
    assert_eq!(result.unwrap_err().message, "declined");
    assert_eq!(lane.get_tip_id().unwrap(), None);
    lane.set_thinking_level(ModelThinkingLevel::High, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
}

#[tokio::test]
async fn passes_bounded_reads_and_commit_metadata_through_command() {
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let observer = lane.clone();
    let commit = lane
        .command(
            move |mut state, reader| {
                Box::pin(async move {
                    let stored = reader
                        .get_value(&lane_config("main"), &BACKGROUND_CONTEXT)
                        .await?
                        .unwrap();
                    assert_eq!(stored.value, serde_json::to_value(seed()).unwrap());
                    state.configuration.thinking_level = ModelThinkingLevel::High;
                    Ok(LaneCommand::Commit {
                        decision: CommitDecision {
                            writes: vec![Write::Value(set_value(
                                &lane_config("main"),
                                serde_json::to_value(&state.configuration).unwrap(),
                            ))],
                            materialize: Arc::new(move |commit| {
                                assert_eq!(
                                    observer.state().configuration.thinking_level,
                                    ModelThinkingLevel::High
                                );
                                commit.clone()
                            }),
                            events: None,
                        },
                        next: Box::new(state),
                    })
                })
            },
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap();
    assert_eq!(commit.seqs.len(), 1);
    assert_eq!(commit.timestamp, 10);
}

#[tokio::test]
async fn sealing_rejects_later_reads_and_commands() {
    let harness = fixture().await;
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    harness.close(&BACKGROUND_CONTEXT).await;
    assert!(lane.get_tip_id().is_err());
    assert!(
        lane.set_thinking_level(ModelThinkingLevel::High, &BACKGROUND_CONTEXT)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn attaches_without_implicit_main_lane() {
    let harness = fixture().await;
    assert!(harness.lanes().unwrap().is_empty());
    assert!(
        harness
            .session
            .branch("main", &BACKGROUND_CONTEXT)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn atomically_acquires_one_lane_under_concurrency() {
    let harness = fixture().await;
    let (left, right) = tokio::join!(
        harness.lane("main", None, &BACKGROUND_CONTEXT),
        harness.lane("main", None, &BACKGROUND_CONTEXT)
    );
    assert!(Arc::ptr_eq(&left.unwrap(), &right.unwrap()));
    assert_eq!(harness.lanes().unwrap().len(), 1);
}

#[tokio::test]
async fn validates_create_at_only_for_missing_lane() {
    let harness = fixture().await;
    assert!(
        harness
            .lane("missing", Some("unknown".into()), &BACKGROUND_CONTEXT)
            .await
            .is_err()
    );
    let first = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let second = harness
        .lane("main", Some("unknown".into()), &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert!(harness.lane("", None, &BACKGROUND_CONTEXT).await.is_err());
    assert!(
        harness
            .lane("bad\0name", None, &BACKGROUND_CONTEXT)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn attaches_to_data_only_branch_without_moving_tip() {
    let harness = fixture().await;
    harness
        .session
        .create_branch("data", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let lane = harness
        .lane("data", Some("ignored".into()), &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert_eq!(lane.get_tip_id().unwrap(), None);
    assert_eq!(lane.state().configuration, seed());
}

#[tokio::test]
async fn restores_complete_lanes_without_main() {
    let harness = fixture().await;
    harness
        .lane("other", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let restored = create_agent_harness(harness.session.clone(), seed(), &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert_eq!(restored.lanes().unwrap()[0].0, "other");
}

#[tokio::test]
async fn rejects_partial_durable_lane_state() {
    let harness = fixture().await;
    harness
        .session
        .set_value(
            &lane_config("partial"),
            serde_json::to_value(seed()).unwrap(),
            &BACKGROUND_CONTEXT,
        )
        .await
        .unwrap();
    assert!(
        create_agent_harness(harness.session.clone(), seed(), &BACKGROUND_CONTEXT)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn persists_name_and_label_updates_and_deletions() {
    let harness = fixture().await;
    harness
        .set_name(Some("named".into()), &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    harness
        .set_label("entry", Some("label".into()), &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert_eq!(
        harness
            .get_name(&BACKGROUND_CONTEXT)
            .await
            .unwrap()
            .as_deref(),
        Some("named")
    );
    assert_eq!(
        harness
            .get_label("entry", &BACKGROUND_CONTEXT)
            .await
            .unwrap()
            .as_deref(),
        Some("label")
    );
    harness.set_name(None, &BACKGROUND_CONTEXT).await.unwrap();
    harness
        .set_label("entry", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert_eq!(harness.get_name(&BACKGROUND_CONTEXT).await.unwrap(), None);
    assert_eq!(
        harness
            .get_label("entry", &BACKGROUND_CONTEXT)
            .await
            .unwrap(),
        None
    );
}

/// Causal regression: the typed `ExecutionToolContext.env` reaches a real tool invocation through
/// the public `prompt` path, built through the real constructor. The lane is obtained from
/// `create_agent_harness_with_options::<ExecutionToolContext>`, so `Config<()>.tools` (the
/// provider-facing definition) and the lane's typed `ToolRunner` are both populated by the
/// constructor — no hand-assigned runner. The faux provider asks `read` to read a real temp file.
#[tokio::test]
async fn typed_tool_context_env_reaches_a_real_read_invocation() {
    use maho_agent::harness::agent_harness::AgentHarnessOptions;
    use maho_agent::harness::env::nodejs::NodeExecutionEnv;
    use maho_agent::harness::runtime::harness::create_agent_harness_with_options;
    use maho_agent::harness::runtime::lane::{PromptInput, RunOutcome};
    use maho_agent::harness::session::types::TerminalStatus;
    use maho_agent::harness::tools::{ExecutionToolContext, ReadToolOptions, create_read_tool};
    use maho_agent::harness::types::{AgentHarnessTool, ExecutionEnv};

    // A real temp directory (auto-removed on drop, even on panic) the read tool must open.
    let dir = tempfile::tempdir().expect("temp dir");
    let marker = "tool-context-marker";
    std::fs::write(dir.path().join("note.txt"), marker).expect("temp file");

    let faux =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let model = faux.get_model(None).expect("faux provider ships a model");
    let models = maho_ai::models::create_models(Some(maho_ai::models::CreateModelsOptions {
        auth: Some(Arc::new(FacadeAuth)),
        ..Default::default()
    }));
    models.set_provider(faux.provider.clone());
    let session = Arc::new(StorageBackedSession::new(
        SessionMetadata {
            id: "typed-context".into(),
            created_at: 1,
            storage_version: 1,
            cwd: None,
            parent_session_id: None,
            legacy_parent_session_path: None,
            path: None,
        },
        Arc::new(MemoryStorage::new(MemoryStorageOptions {
            now: Some(Arc::new(|| 10)),
        })),
        StorageBackedSessionOptions::default(),
    ));
    session.attach();
    let env: Arc<dyn ExecutionEnv> = Arc::new(NodeExecutionEnv::new(
        dir.path().to_string_lossy().to_string(),
    ));
    let tools: Vec<Arc<AgentHarnessTool<ExecutionToolContext>>> = vec![Arc::new(
        create_read_tool::<ExecutionToolContext>(ReadToolOptions {
            auto_resize_images: None,
            image_processor: None,
            folder: None,
        }),
    )];
    let (harness, _open) = create_agent_harness_with_options(
        AgentHarnessOptions::<ExecutionToolContext> {
            session,
            models,
            model: model.clone(),
            thinking_level: None,
            active_tool_names: None,
            tools,
            tool_context: Some(
                maho_agent::harness::agent_harness::ToolContextSource::Value(
                    ExecutionToolContext {
                        env,
                        post_mutate: None,
                    },
                ),
            ),
            system_prompt: None,
            resources: None,
            stream_options: None,
            retry: None,
            compaction: None,
            steering_mode: None,
            follow_up_mode: None,
            tool_execution: None,
            to_provider_messages: None,
            entry_projectors: None,
            on_execution_pipeline: None,
        },
        &BACKGROUND_CONTEXT,
    )
    .await
    .expect("the constructor attaches");
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .expect("lane");

    // The constructor seeded the active tool names and populated the provider-facing config.
    assert_eq!(
        lane.state().configuration.active_tool_names,
        vec!["read".to_owned()]
    );
    assert!(
        lane.read_config()
            .tools
            .iter()
            .any(|tool| tool.name() == "read"),
        "the constructor must project the read tool into the provider-facing Config.tools"
    );

    // One tool-call turn (read note.txt), then a follow-up text answer.
    let arguments = serde_json::json!({"path": "note.txt"})
        .as_object()
        .expect("object args")
        .clone();
    faux.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message(
            maho_ai::providers::faux::faux_tool_call("read", arguments, Some("call-read")),
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(maho_ai::types::StopReason::ToolUse),
                ..Default::default()
            },
        )
        .into(),
        maho_ai::providers::faux::faux_assistant_message("done", Default::default()).into(),
    ]);

    let outcome = lane
        .prompt(
            PromptInput::Text {
                text: "read note.txt".into(),
                images: vec![],
            },
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("prompt does not fault")
        .expect("prompt admits");
    let RunOutcome::Settled(record) = outcome else {
        panic!("expected a settled run")
    };
    assert_eq!(record.status, TerminalStatus::Completed);
    // The tool round-trip reached the provider twice (tool-call turn + follow-up answer).
    assert_eq!(faux.state().call_count, 2);

    // The real read tool output (the temp file contents) is in the durable transcript.
    let entries = lane
        .find_entries(None, &BACKGROUND_CONTEXT)
        .await
        .expect("transcript");
    let tool_result = entries
        .iter()
        .find_map(|entry| {
            match entry
                .kind
                .message()
                .and_then(|message| message.try_as_llm())
            {
                Some(maho_ai::types::Message::ToolResult(message)) => Some(message.clone()),
                _ => None,
            }
        })
        .expect("a tool result was committed");
    assert_eq!(tool_result.tool_name, "read");
    assert!(
        !tool_result.is_error,
        "the read tool failed: {tool_result:?}"
    );
    let text = tool_result
        .content
        .iter()
        .filter_map(|block| match block {
            maho_ai::types::ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains(marker),
        "tool result did not carry the real file content: {text}"
    );
}

/// A `Provider` that records every `cancel_deferred` call and delegates everything else to the
/// wrapped provider. The faux provider records only the handle, so this is the recording provider
/// that proves the auth-resolved request options actually reach the provider.
struct RecordingProvider {
    inner: Arc<dyn maho_ai::models::Provider>,
    cancelled: Mutex<
        Vec<(
            maho_ai::types::DeferredHandle,
            Option<maho_ai::types::ProviderRequestOptions>,
        )>,
    >,
}

impl RecordingProvider {
    fn new(inner: Arc<dyn maho_ai::models::Provider>) -> Self {
        Self {
            inner,
            cancelled: Mutex::new(Vec::new()),
        }
    }
}

impl maho_ai::models::Provider for RecordingProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn get_models(&self) -> Vec<maho_ai::model::Model> {
        self.inner.get_models()
    }
    fn stream(
        &self,
        model: &maho_ai::model::Model,
        context: &maho_ai::types::Context,
        options: Option<maho_ai::types::StreamOptions>,
    ) -> maho_ai::types::AssistantMessageEventStream {
        self.inner.stream(model, context, options)
    }
    fn stream_simple(
        &self,
        model: &maho_ai::model::Model,
        context: &maho_ai::types::Context,
        options: Option<maho_ai::types::SimpleStreamOptions>,
    ) -> maho_ai::types::AssistantMessageEventStream {
        self.inner.stream_simple(model, context, options)
    }
    fn fetch_deferred(
        &self,
        model: &maho_ai::model::Model,
        handle: &maho_ai::types::DeferredHandle,
        options: Option<maho_ai::types::DeferredFetchOptions>,
    ) -> Option<maho_ai::types::AssistantMessageEventStream> {
        self.inner.fetch_deferred(model, handle, options)
    }
    fn cancel_deferred<'a>(
        &'a self,
        model: &'a maho_ai::model::Model,
        handle: &'a maho_ai::types::DeferredHandle,
        options: Option<maho_ai::types::ProviderRequestOptions>,
    ) -> maho_ai::types::BoxFuture<'a, Result<(), String>> {
        let recorded = (handle.clone(), options.clone());
        Box::pin(async move {
            self.cancelled
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(recorded);
            self.inner.cancel_deferred(model, handle, options).await
        })
    }
    fn supports_cancel_deferred(&self) -> bool {
        self.inner.supports_cancel_deferred()
    }
}

/// Causal regression: aborting a deferred operation through the public lane path forwards the exact
/// handle AND the auth-resolved request options to the real provider. The lane is built through the
/// constructor; a recording provider captures the forwarded `(handle, options)`. The suspension
/// event carries the handle, so the test subscribes before driving (no sleeps).
#[tokio::test]
async fn abort_forwards_the_deferred_handle_and_request_options_to_the_provider() {
    use maho_agent::harness::agent_harness::{AgentHarnessOptions, DriveOptions, DriveOutcome};
    use maho_agent::harness::events::HarnessEventPayload;
    use maho_agent::harness::runtime::harness::create_agent_harness_with_options;
    use maho_agent::harness::runtime::lane::PromptInput;
    use maho_agent::harness::session::types::TerminalStatus;
    use maho_ai::types::DeferredHandle;

    let faux = maho_ai::providers::faux::faux_provider(
        maho_ai::providers::faux::RegisterFauxProviderOptions {
            deferred: Some(maho_ai::providers::faux::FauxDeferredOptions {
                pending_fetches: Some(1),
                poll_after_ms: None,
            }),
            ..Default::default()
        },
    )
    .expect("valid faux provider");
    let model = faux.get_model(None).expect("faux provider ships a model");
    let initial_handle = maho_ai::types::DeferredHandle {
        provider: model.provider.clone(),
        model_id: model.id.clone(),
        api: model.api.clone(),
        id: "fixture-deferred".into(),
        expires_at: None,
        poll_after_ms: None,
        data: None,
    };
    faux.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message(
            "",
            maho_ai::providers::faux::FauxAssistantMessageOptions {
                stop_reason: Some(maho_ai::types::StopReason::Deferred),
                deferred: Some(initial_handle),
                ..Default::default()
            },
        )
        .into(),
    ]);
    let recorder = Arc::new(RecordingProvider::new(faux.provider.clone()));
    let models = maho_ai::models::create_models(Some(maho_ai::models::CreateModelsOptions {
        auth: Some(Arc::new(FacadeAuth)),
        ..Default::default()
    }));
    models.set_provider(recorder.clone());
    let session = Arc::new(StorageBackedSession::new(
        SessionMetadata {
            id: "abort-deferred".into(),
            created_at: 1,
            storage_version: 1,
            cwd: None,
            parent_session_id: None,
            legacy_parent_session_path: None,
            path: None,
        },
        Arc::new(MemoryStorage::new(MemoryStorageOptions {
            now: Some(Arc::new(|| 10)),
        })),
        StorageBackedSessionOptions::default(),
    ));
    session.attach();
    let (harness, _open) = create_agent_harness_with_options(
        AgentHarnessOptions::<()> {
            session,
            models,
            model: model.clone(),
            thinking_level: None,
            active_tool_names: None,
            tools: Vec::new(),
            tool_context: None,
            system_prompt: None,
            resources: None,
            stream_options: Some(maho_agent::harness::types::AgentHarnessStreamOptions {
                deferred: Some(maho_ai::types::DeferredOption::Enabled(true)),
                ..Default::default()
            }),
            retry: None,
            compaction: None,
            steering_mode: None,
            follow_up_mode: None,
            tool_execution: None,
            to_provider_messages: None,
            entry_projectors: None,
            on_execution_pipeline: None,
        },
        &BACKGROUND_CONTEXT,
    )
    .await
    .expect("the constructor attaches");
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .expect("lane");

    // Subscribe to the exact deferred-suspension event before driving; it carries the handle.
    let captured: Arc<Mutex<Option<DeferredHandle>>> = Arc::new(Mutex::new(None));
    let suspended = Arc::new(tokio::sync::Notify::new());
    let sink = captured.clone();
    let notify = suspended.clone();
    let _registration = lane.events.on(
        "run_suspend",
        Arc::new(move |event, _context| {
            if let HarnessEventPayload::RunSuspend { deferred, .. } = &event.payload {
                *sink.lock().unwrap_or_else(|error| error.into_inner()) = Some(deferred.clone());
            }
            let notify = notify.clone();
            Box::pin(async move {
                notify.notify_one();
            })
        }),
    );

    let admission = lane
        .accept_prompt(
            PromptInput::Text {
                text: "defer".into(),
                images: vec![],
            },
            None,
            lane_run_settings(),
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("accept deferred prompt")
        .expect("admitted");
    let outcome = lane
        .drive(
            DriveOptions {
                operation_id: admission.operation_id.clone(),
                wait_for_retry: None,
                poll_deferred: None,
            },
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("drive to suspension");
    assert!(
        matches!(outcome, DriveOutcome::WaitingDeferred { .. }),
        "expected a deferred suspension"
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), suspended.notified())
        .await
        .expect("the deferred suspension event fired");
    let handle = captured
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .expect("run_suspend carried the deferred handle");

    // Abort through the public path; reconciliation forwards the handle + options to the provider.
    let requested = lane
        .request_operation_abort(admission.operation_id.clone(), &BACKGROUND_CONTEXT)
        .await
        .expect("abort request")
        .expect("operation matched");
    assert!(requested.newly_requested);
    let settled = lane
        .drive(
            DriveOptions {
                operation_id: admission.operation_id.clone(),
                wait_for_retry: None,
                poll_deferred: None,
            },
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("reconcile drive");
    let DriveOutcome::Settled { outcome } = settled else {
        panic!("aborted drive settled")
    };
    assert_eq!(outcome.status, TerminalStatus::Aborted);

    // The provider received the exact handle and the auth-resolved request options.
    let recorded = recorder
        .cancelled
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let (recorded_handle, recorded_options) = recorded
        .into_iter()
        .find(|(candidate, _)| candidate.id == handle.id)
        .expect("the provider did not receive the cancelled handle");
    assert_eq!(recorded_handle.provider, handle.provider);
    let options = recorded_options.expect("cancellation options must be forwarded");
    assert!(
        options.signal.is_some(),
        "the drive close signal must reach the provider"
    );
    assert_eq!(
        options.api_key.as_deref(),
        Some("fixture"),
        "auth-resolved options must reach the provider"
    );
    // The abort never polled the deferred handle.
    assert_eq!(
        faux.state().deferred_fetch_count,
        0,
        "abort must not poll the deferred handle"
    );
    assert_eq!(
        faux.state().call_count,
        1,
        "only the initial deferred request should reach the provider"
    );
}

/// Pinned `resolveSystemPrompt` (`drive/generation.ts`): a lazy `toolContext` is resolved per
/// request and handed to the `systemPrompt(toolContext, context)` callback.
#[tokio::test]
async fn system_prompt_receives_lazily_resolved_tool_context() {
    use maho_agent::harness::agent_harness::{
        AgentHarnessOptions, AgentHarnessSystemPromptFn, ToolContextSource,
    };
    use maho_agent::harness::runtime::harness::create_agent_harness_with_options;
    use maho_agent::harness::runtime::lane::{PromptInput, RunOutcome};

    let faux =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let model = faux.get_model(None).expect("faux provider ships a model");
    let models = maho_ai::models::create_models(Some(maho_ai::models::CreateModelsOptions {
        auth: Some(Arc::new(FacadeAuth)),
        ..Default::default()
    }));
    models.set_provider(faux.provider.clone());
    faux.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("done", Default::default()).into(),
    ]);
    let session = Arc::new(StorageBackedSession::new(
        SessionMetadata {
            id: "lazy-context".into(),
            created_at: 1,
            storage_version: 1,
            cwd: None,
            parent_session_id: None,
            legacy_parent_session_path: None,
            path: None,
        },
        Arc::new(MemoryStorage::new(MemoryStorageOptions {
            now: Some(Arc::new(|| 10)),
        })),
        StorageBackedSessionOptions::default(),
    ));
    session.attach();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let system_prompt: AgentHarnessSystemPromptFn<String> =
        Arc::new(move |tool_context, _context| {
            let _ = sender.send(tool_context.clone());
            Box::pin(async move { format!("prompt for {}", tool_context.unwrap_or_default()) })
        });
    let (harness, _open) = create_agent_harness_with_options(
        AgentHarnessOptions::<String> {
            session,
            models,
            model: model.clone(),
            thinking_level: None,
            active_tool_names: None,
            tools: Vec::new(),
            tool_context: Some(ToolContextSource::Resolve({
                let resolve: maho_agent::harness::agent_harness::ToolContextResolver<String> =
                    Arc::new(|_context| Box::pin(async { "lazy-context".to_owned() }));
                resolve
            })),
            system_prompt: Some(system_prompt.into()),
            resources: None,
            stream_options: None,
            retry: None,
            compaction: None,
            steering_mode: None,
            follow_up_mode: None,
            tool_execution: None,
            to_provider_messages: None,
            entry_projectors: None,
            on_execution_pipeline: None,
        },
        &BACKGROUND_CONTEXT,
    )
    .await
    .expect("the constructor attaches");
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .expect("lane");
    let outcome = lane
        .prompt(
            PromptInput::Text {
                text: "hi".into(),
                images: vec![],
            },
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("prompt does not fault")
        .expect("prompt admits");
    assert!(matches!(outcome, RunOutcome::Settled(_)));
    let seen = tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
        .await
        .expect("system prompt resolved")
        .expect("sender alive");
    assert_eq!(seen.as_deref(), Some("lazy-context"));
}

/// Pinned `resolveSystemPrompt`: a plain-string `systemPrompt` is used as is and the configured
/// `toolContext` resolver never runs for it.
#[tokio::test]
async fn string_system_prompt_is_used_without_resolving_tool_context() {
    use maho_agent::harness::agent_harness::{
        AgentHarnessOptions, AgentHarnessSystemPrompt, ToolContextResolver, ToolContextSource,
    };
    use maho_agent::harness::runtime::harness::create_agent_harness_with_options;
    use maho_agent::harness::runtime::lane::{PromptInput, RunOutcome};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let faux =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let model = faux.get_model(None).expect("faux provider ships a model");
    let models = maho_ai::models::create_models(Some(maho_ai::models::CreateModelsOptions {
        auth: Some(Arc::new(FacadeAuth)),
        ..Default::default()
    }));
    models.set_provider(faux.provider.clone());
    faux.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("done", Default::default()).into(),
    ]);
    let session = Arc::new(StorageBackedSession::new(
        SessionMetadata {
            id: "string-prompt".into(),
            created_at: 1,
            storage_version: 1,
            cwd: None,
            parent_session_id: None,
            legacy_parent_session_path: None,
            path: None,
        },
        Arc::new(MemoryStorage::new(MemoryStorageOptions {
            now: Some(Arc::new(|| 10)),
        })),
        StorageBackedSessionOptions::default(),
    ));
    session.attach();
    let resolutions = Arc::new(AtomicUsize::new(0));
    let resolve: ToolContextResolver<String> = {
        let resolutions = resolutions.clone();
        Arc::new(move |_context| {
            resolutions.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { "unused".to_owned() })
        })
    };
    let (harness, _open) = create_agent_harness_with_options(
        AgentHarnessOptions::<String> {
            session,
            models,
            model: model.clone(),
            thinking_level: None,
            active_tool_names: None,
            tools: Vec::new(),
            tool_context: Some(ToolContextSource::Resolve(resolve)),
            system_prompt: Some(AgentHarnessSystemPrompt::Text("plain prompt".into())),
            resources: None,
            stream_options: None,
            retry: None,
            compaction: None,
            steering_mode: None,
            follow_up_mode: None,
            tool_execution: None,
            to_provider_messages: None,
            entry_projectors: None,
            on_execution_pipeline: None,
        },
        &BACKGROUND_CONTEXT,
    )
    .await
    .expect("the constructor attaches");
    let lane = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .expect("lane");
    let outcome = lane
        .prompt(
            PromptInput::Text {
                text: "hi".into(),
                images: vec![],
            },
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("prompt does not fault")
        .expect("prompt admits");
    assert!(matches!(outcome, RunOutcome::Settled(_)));
    let log = faux.get_call_log();
    assert_eq!(log.len(), 1);
    assert_eq!(
        log[0].context.system_prompt.as_deref(),
        Some("plain prompt")
    );
    assert_eq!(resolutions.load(Ordering::SeqCst), 0);
}

// --- harness.test.ts: remaining runtime Harness scenarios (senpi 903b8336) ---

/// Pinned harness.test.ts provider wrapper: forwards to faux, recording each `streamSimple`
/// request's `sessionId`.
struct SessionIdRecordingProvider {
    inner: Arc<dyn maho_ai::models::Provider>,
    session_ids: Mutex<Vec<Option<String>>>,
}

impl maho_ai::models::Provider for SessionIdRecordingProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn auth(&self) -> Option<&maho_ai::auth::types::ProviderAuth> {
        self.inner.auth()
    }
    fn get_models(&self) -> Vec<maho_ai::model::Model> {
        self.inner.get_models()
    }
    fn stream(
        &self,
        model: &maho_ai::model::Model,
        context: &maho_ai::types::Context,
        options: Option<maho_ai::types::StreamOptions>,
    ) -> maho_ai::types::AssistantMessageEventStream {
        self.inner.stream(model, context, options)
    }
    fn stream_simple(
        &self,
        model: &maho_ai::model::Model,
        context: &maho_ai::types::Context,
        options: Option<maho_ai::types::SimpleStreamOptions>,
    ) -> maho_ai::types::AssistantMessageEventStream {
        self.session_ids
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(
                options
                    .as_ref()
                    .and_then(|options| options.stream.session_id.clone()),
            );
        self.inner.stream_simple(model, context, options)
    }
}

#[tokio::test]
async fn uses_one_stable_provider_session_id_per_lane() {
    use maho_agent::harness::agent_harness::AgentHarnessOptions;
    use maho_agent::harness::runtime::harness::create_agent_harness_with_options;
    use maho_agent::harness::runtime::lane::PromptInput;
    let faux =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    faux.set_responses(vec![
        maho_ai::providers::faux::faux_assistant_message("main one", Default::default()).into(),
        maho_ai::providers::faux::faux_assistant_message("main two", Default::default()).into(),
        maho_ai::providers::faux::faux_assistant_message("review", Default::default()).into(),
    ]);
    let model = faux.get_model(None).expect("faux provider ships a model");
    let provider = Arc::new(SessionIdRecordingProvider {
        inner: faux.provider.clone(),
        session_ids: Mutex::new(Vec::new()),
    });
    let models = maho_ai::models::create_models(Some(maho_ai::models::CreateModelsOptions {
        auth: Some(Arc::new(FacadeAuth)),
        ..Default::default()
    }));
    models.set_provider(provider.clone());
    let session = Arc::new(StorageBackedSession::new(
        SessionMetadata {
            id: "shared-session".into(),
            created_at: 1,
            storage_version: 1,
            cwd: None,
            parent_session_id: None,
            legacy_parent_session_path: None,
            path: None,
        },
        Arc::new(MemoryStorage::new(MemoryStorageOptions::default())),
        StorageBackedSessionOptions::default(),
    ));
    session.attach();
    let (harness, _open) = create_agent_harness_with_options(
        AgentHarnessOptions::<()> {
            session,
            models,
            model,
            thinking_level: None,
            active_tool_names: Some(vec![]),
            tools: Vec::new(),
            tool_context: None,
            system_prompt: None,
            resources: None,
            stream_options: None,
            retry: None,
            compaction: None,
            steering_mode: None,
            follow_up_mode: None,
            tool_execution: None,
            to_provider_messages: None,
            entry_projectors: None,
            on_execution_pipeline: None,
        },
        &BACKGROUND_CONTEXT,
    )
    .await
    .expect("harness attaches");
    let main = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .expect("main lane");
    let review = harness
        .lane("review", None, &BACKGROUND_CONTEXT)
        .await
        .expect("review lane");
    for (lane, text) in [(&main, "one"), (&main, "two"), (&review, "review")] {
        lane.prompt(
            PromptInput::Text {
                text: text.into(),
                images: vec![],
            },
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("prompt does not fault")
        .expect("prompt admits");
    }
    assert_eq!(
        *provider
            .session_ids
            .lock()
            .unwrap_or_else(|error| error.into_inner()),
        vec![
            Some("shared-session:main".to_owned()),
            Some("shared-session:main".to_owned()),
            Some("shared-session:review".to_owned()),
        ]
    );
}

#[tokio::test]
async fn serializes_commands_from_different_agent_lanes_on_the_one_session_line() {
    use std::time::Duration;
    let harness = fixture().await;
    let main = harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let review = harness
        .lane("review", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let first_order = order.clone();
    let first = tokio::spawn(async move {
        main.command(
            move |_, _| {
                Box::pin(async move {
                    first_order.lock().unwrap().push("main:start");
                    let _ = started_tx.send(());
                    let _ = gate_rx.await;
                    first_order.lock().unwrap().push("main:end");
                    Ok(LaneCommand::Return { result: () })
                })
            },
            &BACKGROUND_CONTEXT,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("main command starts")
        .expect("started sender");
    // The review command must wait for the main command's Session line before planning.
    let (queued_tx, queued_rx) = tokio::sync::oneshot::channel::<()>();
    let second_order = order.clone();
    let second = tokio::spawn(async move {
        let _ = queued_tx.send(());
        review
            .command(
                move |_, _| {
                    Box::pin(async move {
                        second_order.lock().unwrap().push("review");
                        Ok(LaneCommand::Return { result: () })
                    })
                },
                &BACKGROUND_CONTEXT,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), queued_rx)
        .await
        .expect("review command is submitted")
        .expect("queued sender");
    tokio::task::yield_now().await;
    assert_eq!(*order.lock().unwrap(), ["main:start"]);
    gate_tx.send(()).expect("release main command");
    tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("main settles")
        .expect("main task")
        .expect("main command");
    tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .expect("review settles")
        .expect("review task")
        .expect("review command");
    assert_eq!(*order.lock().unwrap(), ["main:start", "main:end", "review"]);
}

#[tokio::test]
async fn keeps_agent_lane_appends_operation_aware_while_exposing_the_branch_surface_directly() {
    use maho_agent::harness::runtime::lane::PromptInput;
    use maho_agent::harness::session::values::{branch_tip, lane_state, pending_entry};
    let (lane, _faux) = facade_lane().await;
    let idle = lane
        .append_custom_entry("idle".into(), None, &BACKGROUND_CONTEXT)
        .await
        .expect("idle append");
    assert_eq!(lane.get_tip_id().unwrap(), Some(idle));

    lane.accept_prompt(
        PromptInput::Text {
            text: "run".into(),
            images: vec![],
        },
        None,
        lane_run_settings(),
        &BACKGROUND_CONTEXT,
    )
    .await
    .expect("accept does not fault")
    .expect("prompt admits");
    let accepted_tip = lane.get_tip_id().unwrap();
    let pending = lane
        .append_custom_entry(
            "pending".into(),
            Some(serde_json::json!({"queued": true})),
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("pending append");

    assert_eq!(lane.get_tip_id().unwrap(), accepted_tip);
    let read = |address: maho_agent::harness::session::values::Value| {
        let session = lane.session.clone();
        async move {
            session
                .get_value(&address, &BACKGROUND_CONTEXT)
                .await
                .unwrap()
                .map(|stored| stored.value)
        }
    };
    assert_eq!(
        read(branch_tip("main")).await,
        Some(serde_json::to_value(&accepted_tip).unwrap())
    );
    assert_eq!(
        read(pending_entry(&pending)).await,
        Some(
            serde_json::json!({"type": "custom", "customType": "pending", "payload": {"queued": true}})
        )
    );
    assert_eq!(
        read(lane_state("main")).await.expect("lane state")["inbox"],
        serde_json::json!([{"entryId": pending, "kind": "write"}])
    );
}

#[tokio::test]
async fn preserves_value_update_publication_and_delivery() {
    let harness = Arc::new(fixture().await);
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = seen.clone();
    let reader = harness.clone();
    let _subscription = harness.events.on(
        "value_update",
        Arc::new(move |event, _| {
            let sink = sink.clone();
            let reader = reader.clone();
            Box::pin(async move {
                let maho_agent::harness::events::HarnessEventPayload::ValueUpdate { value, .. } =
                    &event.payload
                else {
                    return;
                };
                let entry = if value == "session_name" {
                    format!(
                        "name:{}",
                        reader
                            .get_name(&BACKGROUND_CONTEXT)
                            .await
                            .unwrap()
                            .unwrap_or_default()
                    )
                } else {
                    value.clone()
                };
                sink.lock().unwrap().push(entry);
            })
        }),
    );

    harness
        .set_name(Some("named".into()), &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    harness
        .set_label("entry", Some("label".into()), &BACKGROUND_CONTEXT)
        .await
        .unwrap();

    assert_eq!(
        harness.get_name(&BACKGROUND_CONTEXT).await.unwrap(),
        Some("named".into())
    );
    assert_eq!(
        harness
            .get_label("entry", &BACKGROUND_CONTEXT)
            .await
            .unwrap(),
        Some("label".into())
    );
    assert_eq!(*seen.lock().unwrap(), ["name:named", "entry_label"]);
}

#[tokio::test]
async fn memory_session_repo_creation_also_remains_branchless() {
    use maho_agent::harness::session::types::{SessionCreateOptions, SessionRepo};
    use maho_agent::harness::session::{MemorySessionRepo, MemorySessionRepoOptions};
    let repo = MemorySessionRepo::new(MemorySessionRepoOptions::default());
    let session = repo
        .create(
            SessionCreateOptions {
                id: Some("repo-session".into()),
                parent_session_id: None,
            },
            &BACKGROUND_CONTEXT,
        )
        .await
        .expect("create session");
    assert!(
        session
            .branch("main", &BACKGROUND_CONTEXT)
            .await
            .expect("branch lookup")
            .is_none()
    );
    session.close(&BACKGROUND_CONTEXT).await;
    repo.close(&BACKGROUND_CONTEXT).await;
}

/// Pinned `harness.lanes(context)` returns `LaneInfo { name, tipId, operation }` per loaded lane
/// (harness.test.ts: `toMatchObject([{ name: "main", tipId: null }])`).
#[tokio::test]
async fn lane_infos_report_name_tip_and_current_operation() {
    let harness = fixture().await;
    assert!(
        harness
            .lane_infos(&BACKGROUND_CONTEXT)
            .await
            .unwrap()
            .is_empty()
    );
    harness
        .lane("main", None, &BACKGROUND_CONTEXT)
        .await
        .unwrap();
    assert_eq!(
        harness.lane_infos(&BACKGROUND_CONTEXT).await.unwrap(),
        vec![maho_agent::harness::agent_harness::LaneInfo {
            name: "main".into(),
            tip_id: None,
            operation: None,
        }]
    );
    harness.close(&BACKGROUND_CONTEXT).await;
    assert!(harness.lane_infos(&BACKGROUND_CONTEXT).await.is_err());
}
