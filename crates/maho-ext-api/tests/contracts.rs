use maho_ext_api::*;
use std::sync::{Arc, Mutex};

#[test]
fn public_tool_guards_and_default_profile_preserve_contract_values() {
    let call = ToolCallEvent {
        tool_call_id: "call".into(),
        tool_name: "bash".into(),
        input: JsonValue::Null,
        parent_tool_call_id: None,
    };
    assert!(is_tool_call_event_type("bash", &call));
    assert!(!is_tool_call_event_type("read", &call));
    let mut result = ToolResultEvent {
        tool_call_id: "call".into(),
        tool_name: String::new(),
        input: JsonValue::Null,
        content: vec![],
        details: None,
        is_error: false,
        usage: None,
    };
    type ResultGuard = fn(&ToolResultEvent) -> bool;
    let guards: [(&str, ResultGuard); 8] = [
        ("bash", is_bash_tool_result),
        ("powershell", is_power_shell_tool_result),
        ("read", is_read_tool_result),
        ("edit", is_edit_tool_result),
        ("write", is_write_tool_result),
        ("grep", is_grep_tool_result),
        ("find", is_find_tool_result),
        ("ls", is_ls_tool_result),
    ];
    for (name, guard) in guards {
        result.tool_name = name.into();
        assert!(guard(&result));
        result.tool_name = "custom".into();
        assert!(!guard(&result));
    }
    let profile = std::hint::black_box(DEFAULT_EXTENSION_SESSION_PROFILE);
    assert_eq!(profile.session_context, EMPTY_SESSION_CONTEXT);
    assert!(!profile.shared_host_enabled);
    assert_eq!(profile.session_kind, SessionKind::Interactive);
    let execute: maho_tools::definition::ToolExecutor =
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("done")) }));
    let tool = ToolDefinition::new(
        "identity",
        "identity",
        JsonValue::Object(Default::default()),
        execute,
    );
    let retained = tool.execute.clone();
    assert!(Arc::ptr_eq(&define_tool(tool).execute, &retained));
}

#[test]
fn kernel_tool_scope_preserves_allow_and_deny_lists() {
    let names = KernelToolInvokeScope {
        allow: Some(vec!["read".into(), "grep".into()]),
        deny: Some(vec!["write".into()]),
    };
    assert_eq!(
        names
            .allow
            .as_deref()
            .map(|values| values.iter().map(String::as_str).collect::<Vec<_>>()),
        Some(vec!["read", "grep"])
    );
    assert_eq!(
        names
            .deny
            .as_deref()
            .map(|values| values.iter().map(String::as_str).collect::<Vec<_>>()),
        Some(vec!["write"])
    );
    assert!(current_kernel_tools().is_none());
}

#[test]
fn every_event_kind_roundtrips_without_duplicate_names() {
    let names: std::collections::BTreeSet<_> =
        EventKind::ALL.iter().map(|kind| kind.as_str()).collect();
    // senpi-tip packages/coding-agent/src/core/extensions/types.ts includes
    // ui_prompt_start, ui_prompt_end, and input_disposition as well as the wake events.
    assert_eq!(names.len(), 53);
    for kind in EventKind::ALL {
        assert_eq!(EventKind::parse(kind.as_str()), Some(kind));
    }
    assert_eq!(EventKind::parse("missing"), None);
}

#[test]
fn event_bus_subscription_drop_unsubscribes_and_keeps_order() {
    let bus = EventBus::default();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let first_seen = Arc::clone(&seen);
    let first = bus.on("x", Arc::new(move |_| first_seen.lock().unwrap().push(1)));
    let second_seen = Arc::clone(&seen);
    let second = bus.on("x", Arc::new(move |_| second_seen.lock().unwrap().push(2)));
    bus.emit("x", &JsonValue::Null);
    drop(first);
    bus.emit("x", &JsonValue::Null);
    assert_eq!(*seen.lock().unwrap(), vec![1, 2, 2]);
    drop(second);
}

#[test]
fn flag_defaults_are_first_wins_and_cli_values_override() {
    let runtime = ExtensionRuntime::default();
    let mut api = ExtensionApi::new(
        LoadedExtension::new("first", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime.clone(),
    );
    api.register_flag(
        "enabled",
        FlagType::Boolean {
            default: Some(true),
        },
        None,
    );
    api.register_flag(
        "enabled",
        FlagType::Boolean {
            default: Some(false),
        },
        None,
    );
    assert_eq!(api.get_flag("enabled"), Some(FlagValue::Boolean(true)));
    api.set_flag("enabled", FlagValue::Boolean(false));
    assert_eq!(api.get_flag("enabled"), Some(FlagValue::Boolean(false)));
}

#[test]
fn runtime_invalidation_preserves_first_reason_and_rejects_actions() {
    let runtime = ExtensionRuntime::default();
    runtime.invalidate("replacement");
    runtime.invalidate("later");
    assert_eq!(runtime.assert_active().unwrap_err().message, "replacement");
}

/// The mode a started session inherits is read from the session's flags, a blank value counting as
/// unset, and a retired runtime fails the read so each caller applies its own policy.
#[test]
fn child_permissions_read_the_session_flags_and_fail_on_a_retired_runtime() {
    let runtime = ExtensionRuntime::default();
    assert!(ChildPermissions::read(&runtime).expect("live").is_empty());
    runtime.set_flag(
        PERMISSION_PRESET_FLAG,
        FlagValue::String("read-only".into()),
    );
    runtime.set_flag(PERMISSION_RULES_FLAG, FlagValue::String(" ".into()));
    let read = ChildPermissions::read(&runtime).expect("live");
    assert_eq!(read.preset.as_deref(), Some("read-only"));
    assert_eq!(read.rules, None);
    assert_eq!(read.args(), ["--permission-preset", "read-only"]);
    runtime.set_flag(NO_MEMORY_FLAG, FlagValue::Boolean(true));
    runtime.set_flag(NO_MCP_FLAG, FlagValue::Boolean(true));
    assert_eq!(
        ChildPermissions::read(&runtime).expect("live").args(),
        [
            "--permission-preset",
            "read-only",
            "--no-memory",
            "--no-mcp"
        ]
    );
    runtime.invalidate("replaced");
    let retired = ChildPermissions::read(&runtime).expect_err("retired");
    assert_eq!(retired.message, "replaced");
}

#[test]
fn stale_legacy_registration_throws_without_mutating_extension() {
    let runtime = ExtensionRuntime::default();
    let mut api = api(runtime.clone());
    runtime.invalidate("replacement");
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        api.register_flag(
            "late",
            FlagType::Boolean {
                default: Some(true),
            },
            None,
        );
    }))
    .unwrap_err();
    assert_eq!(
        failure.downcast_ref::<ExtensionFailure>().unwrap().message,
        "replacement"
    );
    assert!(api.registered.flags.is_empty());
}

fn api(runtime: ExtensionRuntime) -> ExtensionApi {
    ExtensionApi::new(
        LoadedExtension::new("test", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime,
    )
}
#[tokio::test]
async fn callable_watch_replay_live_refresh_rollback_and_invalidation_share_bus_state() {
    let events = EventBus::default();
    let scope = events.registration_scope();
    let registration = RegisteredConfigWatch {
        id: "omo".into(),
        display_name: "config".into(),
        targets: vec![],
        validate: Arc::new(|_| {
            Box::pin(async {
                Ok(ConfigWatchValidation::Rejected {
                    errors: vec!["sticky".into()],
                })
            })
        }),
    };
    scope.publish_config_watch("owner", registration.clone());
    let retained = events.config_watch_registrations();
    assert_eq!(
        (retained[0].1.validate)(vec![]).await.unwrap(),
        ConfigWatchValidation::Rejected {
            errors: vec!["sticky".into()]
        }
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&seen);
    let (sender, mut receiver) = tokio::sync::oneshot::channel();
    let sender = Arc::new(Mutex::new(Some(sender)));
    let _subscription = events.on_native::<(String, RegisteredConfigWatch)>(
        CONFIG_WATCH_REGISTER_CHANNEL,
        Arc::new(move |(path, registration)| {
            let sender = sender.lock().unwrap().take();
            if let Some(sender) = sender {
                let observed = Arc::clone(&observed);
                let path = path.clone();
                let registration = registration.clone();
                tokio::spawn(async move {
                    let validation = (registration.validate)(vec![]).await.unwrap();
                    observed.lock().unwrap().push((path, validation));
                    let _ = sender.send(());
                });
            }
        }),
    );
    scope.publish_config_watch("owner", registration);
    tokio::time::timeout(std::time::Duration::from_secs(5), &mut receiver)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(events.config_watch_registrations().len(), 1);
    assert_eq!(seen.lock().unwrap().len(), 1);
    let checkpoint = events.registration_checkpoint();
    let failed = events.registration_scope();
    failed.publish_config_watch(
        "failed",
        RegisteredConfigWatch {
            id: "failed".into(),
            display_name: "failed".into(),
            targets: vec![],
            validate: Arc::new(|_| Box::pin(async { Ok(ConfigWatchValidation::Ok) })),
        },
    );
    events.rollback_registration(checkpoint);
    failed.invalidate_registration();
    assert_eq!(events.config_watch_registrations().len(), 1);
    scope.invalidate_registration();
    assert!(events.config_watch_registrations().is_empty());
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || scope.publish_config_watch("late", retained[0].1.clone())
        ))
        .is_err()
    );
}

#[test]
fn extension_tool_executor_is_published_only_after_factory_commit() {
    let runtime = ExtensionRuntime::default();
    let scope = runtime.registration_scope();
    let mut api = api(scope.clone());
    let definition = ToolDefinition::new(
        "full",
        "full",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("legacy")) })),
    );
    api.register_tool_with_extension_context(
        definition,
        Arc::new(|_, _, _, _, _| Box::pin(async { Ok(AgentToolResult::text("full")) })),
    )
    .unwrap();
    assert!(runtime.extension_tool_executor("test", "full").is_none());
    scope.commit_registration().unwrap();
    assert!(runtime.extension_tool_executor("test", "full").is_some());
    let failed = runtime.registration_scope();
    let mut failed_api = self::api(failed.clone());
    let definition = ToolDefinition::new(
        "failed",
        "failed",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("legacy")) })),
    );
    failed_api
        .register_tool_with_extension_context(
            definition,
            Arc::new(|_, _, _, _, _| Box::pin(async { Ok(AgentToolResult::text("failed")) })),
        )
        .unwrap();
    failed.invalidate_registration("failed");
    assert!(runtime.extension_tool_executor("test", "failed").is_none());
}

#[test]
fn context_executor_and_renderers_register_together() {
    let runtime = ExtensionRuntime::default();
    let scope = runtime.registration_scope();
    let mut api = api(scope.clone());
    let definition = ToolDefinition::new(
        "combined",
        "combined",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("legacy")) })),
    );
    let execute: ExtensionToolExecutor =
        Arc::new(|_, _, _, _, _| Box::pin(async { Ok(AgentToolResult::text("done")) }));
    let renderers = ToolRenderers::<(), JsonValue> {
        render_call: None,
        render_result: None,
    };
    api.register_tool_with_extension_context_and_renderers(definition, execute, renderers)
        .unwrap();
    assert!(
        api.registered
            .erased_tool_renderers
            .contains_key("combined")
    );
    assert!(
        runtime
            .extension_tool_executor("test", "combined")
            .is_none()
    );
    scope.commit_registration().unwrap();
    assert!(
        runtime
            .extension_tool_executor("test", "combined")
            .is_some()
    );
    assert!(
        runtime
            .live_erased_tool_renderer("test", "combined")
            .is_some_and(|renderer| renderer.is_some())
    );
}

#[test]
fn captured_api_event_bus_rejects_access_after_runtime_replacement() {
    let runtime = ExtensionRuntime::default();
    let api = api(runtime.clone());
    let captured = api.events.clone();
    runtime.invalidate("replacement");
    let error = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        captured.emit("late", &JsonValue::Null)
    }))
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<ExtensionFailure>().unwrap().message,
        "replacement"
    );
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || captured.on("late", Arc::new(|_| {}))
        ))
        .is_err()
    );
}

/// The stale guard is the intended cancellation of a retired runtime's work, so it keeps panicking;
/// the report must point at the call that outlived its runtime, not at the guard inside this crate.
#[test]
fn a_stale_bus_panic_is_reported_at_the_offending_caller() {
    let runtime = ExtensionRuntime::default();
    let api = api(runtime.clone());
    let captured = api.events.clone();
    runtime.invalidate("replacement");
    let reported: Arc<Mutex<Option<String>>> = Arc::default();
    let sink = Arc::clone(&reported);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if info.payload().is::<ExtensionFailure>() {
            *sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                info.location().map(|location| location.file().to_owned());
        }
    }));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        captured.emit("late", &JsonValue::Null)
    }));
    std::panic::set_hook(previous);
    assert!(outcome.is_err());
    let file = reported
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    assert!(file.is_some_and(|file| file.ends_with("contracts.rs")));
}
#[derive(Default)]
struct Providers(Mutex<Vec<String>>);
impl ExtensionProviderActions for Providers {
    fn register_provider(
        &self,
        registration: ProviderRegistration,
        path: &str,
    ) -> Result<(), ExtensionFailure> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(format!("{}:{path}", registration.name()));
        Ok(())
    }
    fn unregister_provider(&self, name: &str, _: &str) -> Result<(), ExtensionFailure> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(format!("remove:{name}"));
        Ok(())
    }
}
#[test]
fn providers_queue_in_order_then_register_immediately_after_binding() {
    let runtime = ExtensionRuntime::default();
    let api = api(runtime.clone());
    api.register_provider("first", ProviderConfig::default())
        .unwrap();
    api.register_provider("removed", ProviderConfig::default())
        .unwrap();
    api.unregister_provider("removed").unwrap();
    api.register_provider("second", ProviderConfig::default())
        .unwrap();
    let providers = Arc::new(Providers::default());
    runtime.bind_providers(providers.clone()).unwrap();
    api.register_provider("third", ProviderConfig::default())
        .unwrap();
    api.unregister_provider("first").unwrap();
    assert_eq!(
        *providers.0.lock().unwrap(),
        ["first:test", "second:test", "third:test", "remove:first"]
    );
    runtime.invalidate("reloaded");
    runtime.dispose_providers().unwrap();
    assert_eq!(
        *providers.0.lock().unwrap(),
        [
            "first:test",
            "second:test",
            "third:test",
            "remove:first",
            "remove:second",
            "remove:third"
        ]
    );
    runtime.dispose_providers().unwrap();
    assert_eq!(providers.0.lock().unwrap().len(), 6);
}

#[test]
fn factory_runtime_stages_flags_and_provider_changes_until_commit() {
    let runtime = ExtensionRuntime::default();
    let providers = Arc::new(Providers::default());
    runtime.bind_providers(providers.clone()).unwrap();
    let scope = runtime.registration_scope();
    let mut api = api(scope.clone());
    api.register_flag(
        "pending",
        FlagType::String {
            default: Some("default".into()),
        },
        None,
    );
    api.register_provider("one", ProviderConfig::default())
        .unwrap();
    api.unregister_provider("one").unwrap();
    assert_eq!(
        api.get_flag("pending"),
        Some(FlagValue::String("default".into()))
    );
    assert_eq!(runtime.get_flag("pending"), None);
    assert!(providers.0.lock().unwrap().is_empty());
    runtime.set_flag("pending", FlagValue::String("external".into()));
    scope.commit_registration().unwrap();
    assert_eq!(
        runtime.get_flag("pending"),
        Some(FlagValue::String("external".into()))
    );
    assert_eq!(*providers.0.lock().unwrap(), ["one:test", "remove:one"]);
    api.register_provider("two", ProviderConfig::default())
        .unwrap();
    assert_eq!(providers.0.lock().unwrap().last().unwrap(), "two:test");
}

#[test]
fn discarded_factory_does_not_revert_another_runtime_writer() {
    let runtime = ExtensionRuntime::default();
    let scope = runtime.registration_scope();
    let mut api = api(scope.clone());
    api.register_flag(
        "pending",
        FlagType::Boolean {
            default: Some(true),
        },
        None,
    );
    let leaked = api
        .register_read_classifier(Arc::new(|_, _| {
            Some(CompactReadClassification {
                kind: CompactReadKind::Docs,
                label: "discard".into(),
                headline: None,
            })
        }))
        .unwrap();
    let good = ExtensionApi::new(
        LoadedExtension::new("good", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime.clone(),
    );
    let retained = good
        .register_read_classifier(Arc::new(|_, _| {
            Some(CompactReadClassification {
                kind: CompactReadKind::Docs,
                label: "keep".into(),
                headline: None,
            })
        }))
        .unwrap();
    runtime.set_flag("external", FlagValue::Boolean(false));
    scope.invalidate_registration("failed");
    assert_eq!(runtime.get_flag("pending"), None);
    assert_eq!(
        runtime.get_flag("external"),
        Some(FlagValue::Boolean(false))
    );
    assert!(scope.commit_registration().is_err());
    assert_eq!(
        runtime
            .classify_read(std::path::Path::new("/docs"), std::path::Path::new("/tmp"))
            .unwrap()
            .label,
        "keep"
    );
    drop((leaked, retained));
}
#[test]
fn invalidation_rejects_provider_changes_and_discards_pending_registrations() {
    let runtime = ExtensionRuntime::default();
    let api = api(runtime.clone());
    api.register_provider("queued", ProviderConfig::default())
        .unwrap();
    runtime.invalidate("old generation");
    assert_eq!(
        api.unregister_provider("queued").unwrap_err().message,
        "old generation"
    );
    assert!(
        runtime
            .bind_providers(Arc::new(Providers::default()))
            .is_err()
    );
}
#[test]
fn read_classifiers_are_first_wins_and_unsubscribe_on_drop_or_invalidation() {
    let runtime = ExtensionRuntime::default();
    let api = api(runtime.clone());
    let make = |label: &'static str| -> ReadClassifier {
        Arc::new(move |_, _| {
            Some(CompactReadClassification {
                kind: CompactReadKind::Docs,
                label: label.into(),
                headline: None,
            })
        })
    };
    let first = api.register_read_classifier(make("first")).unwrap();
    let _second = api.register_read_classifier(make("second")).unwrap();
    assert_eq!(
        runtime
            .classify_read(std::path::Path::new("/docs"), &api.cwd)
            .unwrap()
            .label,
        "first"
    );
    drop(first);
    assert_eq!(
        runtime
            .classify_read(std::path::Path::new("/docs"), &api.cwd)
            .unwrap()
            .label,
        "second"
    );
    runtime.invalidate("reload");
    assert!(
        runtime
            .classify_read(std::path::Path::new("/docs"), &api.cwd)
            .is_none()
    );
}
#[test]
fn classifier_panics_do_not_block_later_classifiers() {
    let runtime = ExtensionRuntime::default();
    let api = api(runtime.clone());
    let _bad = api
        .register_read_classifier(Arc::new(|_, _| panic!("classifier")))
        .unwrap();
    let _good = api
        .register_read_classifier(Arc::new(|_, _| {
            Some(CompactReadClassification {
                kind: CompactReadKind::Memory,
                label: "memory".into(),
                headline: None,
            })
        }))
        .unwrap();
    assert_eq!(
        runtime
            .classify_read(std::path::Path::new("/memory"), &api.cwd)
            .unwrap()
            .kind,
        CompactReadKind::Memory
    );
}
#[test]
fn session_actions_fail_explicitly_before_host_binding() {
    let api = api(ExtensionRuntime::default());
    assert!(api.set_session_name("name").is_err());
    assert!(api.get_session_name().is_err());
    assert!(api.get_active_tools().is_err());
    assert!(api.set_active_tools(vec![]).is_err());
    assert!(api.get_commands().is_err());
    assert!(api.get_thinking_level().is_err());
    assert!(api.set_session_fast_mode(true).is_err());
}

#[test]
fn mcp_registration_requires_the_enabled_transport_endpoint() {
    let mut api = api(ExtensionRuntime::default());
    assert!(
        api.try_register_mcp_server("stdio", McpServerDeclaration::default())
            .is_err()
    );
    assert!(
        api.try_register_mcp_server(
            "http",
            McpServerDeclaration {
                transport: Some(McpTransport::Http),
                url: Some("  ".into()),
                ..Default::default()
            }
        )
        .is_err()
    );
    api.try_register_mcp_server(
        "disabled",
        McpServerDeclaration {
            enabled: Some(false),
            ..Default::default()
        },
    )
    .unwrap();
    api.try_register_mcp_server(
        "inferred",
        McpServerDeclaration {
            url: Some("https://example.invalid/mcp".into()),
            ..Default::default()
        },
    )
    .unwrap();
    api.try_register_mcp_server(
        "explicit",
        McpServerDeclaration {
            transport: Some(McpTransport::Stdio),
            command: Some("server".into()),
            url: Some("ignored".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(api.registered.mcp_servers.len(), 3);
    api.runtime.invalidate("reloaded");
    assert!(
        api.try_register_mcp_server(
            "late",
            McpServerDeclaration {
                enabled: Some(false),
                ..Default::default()
            }
        )
        .is_err()
    );
}

#[test]
fn failed_queued_provider_does_not_discard_later_registrations() {
    struct Selective(Providers);
    impl ExtensionProviderActions for Selective {
        fn register_provider(
            &self,
            registration: ProviderRegistration,
            path: &str,
        ) -> Result<(), ExtensionFailure> {
            if registration.name() == "bad" {
                return Err(ExtensionFailure::new("invalid provider"));
            }
            self.0.register_provider(registration, path)
        }
        fn unregister_provider(&self, name: &str, path: &str) -> Result<(), ExtensionFailure> {
            self.0.unregister_provider(name, path)
        }
    }
    let runtime = ExtensionRuntime::default();
    let api = api(runtime.clone());
    api.register_provider("bad", ProviderConfig::default())
        .unwrap();
    api.register_provider("good", ProviderConfig::default())
        .unwrap();
    let actions = Arc::new(Selective(Providers::default()));
    runtime.bind_providers(actions.clone()).unwrap();
    assert_eq!(*actions.0.0.lock().unwrap(), ["good:test"]);
    let errors = runtime.take_provider_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].extension_path, "test");
    assert_eq!(errors[0].event, "register_provider");
    assert!(runtime.take_provider_errors().is_empty());
}

#[test]
fn checked_tool_registration_rejects_reserved_name_and_nonobject_schema() {
    let mut api = api(ExtensionRuntime::default());
    let execute: maho_tools::definition::ToolExecutor =
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) }));
    assert!(
        api.try_register_tool(ToolDefinition::new(
            "tool_search",
            "reserved",
            JsonValue::Object(Default::default()),
            execute.clone()
        ))
        .is_err()
    );
    assert!(
        api.try_register_tool(ToolDefinition::new(
            "bad",
            "bad schema",
            JsonValue::Null,
            execute.clone()
        ))
        .is_err()
    );
    api.try_register_tool(ToolDefinition::new(
        "good",
        "valid",
        JsonValue::Object(Default::default()),
        execute.clone(),
    ))
    .unwrap();
    assert_eq!(api.registered.tools.len(), 1);
    api.runtime.invalidate("replaced");
    assert!(
        api.try_register_tool(ToolDefinition::new(
            "later",
            "stale",
            JsonValue::Object(Default::default()),
            execute
        ))
        .is_err()
    );
}

#[test]
fn ui_prompt_events_expose_their_wire_reason_discriminant() {
    let event = ExtensionEvent::UiPromptStart {
        kind: UiPromptKind::Input,
        title: None,
    };
    assert_eq!(event.ui_prompt_reason().unwrap().as_str(), "ui_prompt");
    assert_eq!(
        event.ui_prompt_start_event(),
        Some(UiPromptStartEvent {
            reason: UiPromptReason::UiPrompt,
            kind: UiPromptKind::Input,
            title: None
        })
    );
    assert!(event.ui_prompt_end_event().is_none());
    assert!(event.system_prompt_change_source().is_none());
}

struct FactoryHost;
impl ExtensionTuiHost for FactoryHost {
    fn request_render(&self) {}
    fn dimensions(&self) -> (u16, u16) {
        (80, 24)
    }
}
struct FooterData;
impl ReadonlyFooterDataProvider for FooterData {
    fn get_git_branch(&self) -> Option<String> {
        Some("work".into())
    }
    fn get_extension_statuses(&self) -> std::collections::BTreeMap<String, String> {
        [("status".into(), "ready".into())].into_iter().collect()
    }
    fn get_available_provider_count(&self) -> usize {
        2
    }
    fn on_branch_change(&self, _: Arc<dyn Fn() + Send + Sync>) -> UiUnsubscribe {
        Box::new(|| {})
    }
}
struct FactoryComponent(String);
impl Component for FactoryComponent {
    fn render(&mut self, _: usize) -> Vec<String> {
        vec![self.0.clone()]
    }
    fn invalidate(&mut self) {}
}
#[test]
fn footer_factory_receives_tui_and_readonly_footer_data() {
    let factory: FooterComponentFactory = Arc::new(|tui, _, data| {
        Box::new(FactoryComponent(format!(
            "{}:{}:{}",
            tui.dimensions().0,
            data.get_git_branch().unwrap(),
            data.get_available_provider_count()
        )))
    });
    let mut component = factory(&FactoryHost, &Theme::default(), &FooterData);
    assert_eq!(component.render(80), ["80:work:2"]);
}

#[test]
fn theme_guest_foreground_bold_and_color_mode_prefixes() {
    let theme = Theme {
        colors: [
            ("accent".into(), "\x1b[38;2;1;2;3m".into()),
            ("muted".into(), "\x1b[38;5;8m".into()),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    assert_eq!(theme.fg("accent", "x"), "\x1b[38;2;1;2;3mx\x1b[39m");
    assert_eq!(theme.fg("missing", "x"), "\x1b[39mx\x1b[39m");
    let only_256 = Theme {
        colors: [("accent".into(), "\x1b[38;5;8m".into())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    assert_eq!(only_256.fg("accent", "x"), "\x1b[38;5;8mx\x1b[39m");
}

#[test]
fn theme_guest_background_keys_and_49_reset() {
    let theme = Theme {
        backgrounds: [("selectedBg".into(), "\x1b[48;5;236m".into())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    assert_eq!(theme.bg("selectedBg", "x"), "\x1b[48;5;236mx\x1b[49m");
    assert_eq!(theme.bg("ToolErrorBg", "x"), "\x1b[49mx\x1b[49m");
    assert_eq!(
        theme.bg("selectedBg", &theme.fg("text", "status")),
        "\x1b[48;5;236m\x1b[39mstatus\x1b[39m\x1b[49m"
    );
}

#[test]
fn provider_extra_body_rejects_nonobjects_before_queuing_registration() {
    let runtime = ExtensionRuntime::default();
    let api = api(runtime.clone());
    let config = ProviderConfig {
        extra_body: Some(JsonValue::Array(Vec::new())),
        ..Default::default()
    };
    assert!(api.register_provider("invalid", config).is_err());
    assert!(
        api.register_provider(
            "missing-api",
            ProviderConfig {
                stream_simple: Some(Arc::new(|_, _, _| panic!(
                    "invalid registration must not invoke the stream"
                ))),
                ..Default::default()
            }
        )
        .is_err()
    );
    assert!(
        api.register_provider_with_options(
            "invalid-options",
            ProviderConfigOptions {
                config: ProviderConfig {
                    extra_body: Some(JsonValue::Bool(false)),
                    ..Default::default()
                },
                ..Default::default()
            }
        )
        .is_err()
    );
    let providers = Arc::new(Providers::default());
    runtime.bind_providers(providers.clone()).unwrap();
    assert!(providers.0.lock().unwrap().is_empty());
    api.register_provider(
        "valid",
        ProviderConfig {
            extra_body: Some(JsonValue::Object(Default::default())),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(*providers.0.lock().unwrap(), ["valid:test"]);
    api.register_provider_object(
        "typed",
        ProviderObjectConfig {
            extra_body: Some(
                [("enabled".into(), JsonValue::Bool(true))]
                    .into_iter()
                    .collect(),
            ),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(*providers.0.lock().unwrap(), ["valid:test", "typed:test"]);
}

#[test]
fn typed_tool_renderer_retains_state_across_render_calls() {
    let renderer: ToolCallRenderer<usize, String> = Arc::new(|args, _, context| {
        context.state += 1;
        Box::new(FactoryComponent(format!("{args}:{}", context.state)))
    });
    let mut context = ToolRenderContext {
        args: "input".into(),
        tool_call_id: "call".into(),
        invalidate: std::rc::Rc::new(|| {}),
        last_component: None,
        state: 0,
        cwd: "/tmp".into(),
        execution_started: true,
        args_complete: true,
        is_partial: false,
        expanded: false,
        show_images: false,
        image_protocol: None,
        is_error: false,
        has_result: None,
        spinner_frame: None,
    };
    let mut first = renderer(&"input".into(), &Theme::default(), &mut context);
    assert_eq!(first.render(80), ["input:1"]);
    context.last_component = Some(first);
    let mut second = renderer(&"input".into(), &Theme::default(), &mut context);
    assert_eq!(second.render(80), ["input:2"]);
    let mut api = api(ExtensionRuntime::default());
    api.register_tool_with_renderers(
        ToolDefinition::new(
            "rendered",
            "rendered",
            JsonValue::Object(Default::default()),
            Arc::new(|_| Box::pin(async { Ok(ToolResult::text("complete")) })),
        ),
        ToolRenderers {
            render_call: Some(renderer),
            render_result: None,
        },
    )
    .unwrap();
    let renderers = api.registered.tool_renderers["rendered"]
        .clone()
        .downcast::<ToolRenderers<usize, String>>()
        .unwrap();
    let mut session = ToolRendererSession { renderers, context };
    assert_eq!(
        session.render_call(&Theme::default(), 80).unwrap(),
        ["input:3"]
    );
    assert!(session.context.last_component.is_some());
    api.register_tool(ToolDefinition::new(
        "rendered",
        "replacement",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("replacement")) })),
    ));
    assert!(!api.registered.tool_renderers.contains_key("rendered"));
}

#[test]
fn context_executor_and_renderers_publish_without_a_registration_scope() {
    let mut api = api(ExtensionRuntime::default());
    let executor: ExtensionToolExecutor =
        Arc::new(|_, _, _, _, _| Box::pin(async { Ok(AgentToolResult::text("done")) }));
    let renderers = ToolRenderers::<(), JsonValue> {
        render_call: None,
        render_result: None,
    };
    api.register_tool_with_extension_context_and_renderers(
        ToolDefinition::new(
            "combined",
            "combined",
            JsonValue::Object(Default::default()),
            Arc::new(|_| Box::pin(async { Ok(ToolResult::text("done")) })),
        ),
        executor,
        renderers,
    )
    .unwrap();

    assert!(
        api.registered
            .erased_tool_renderers
            .contains_key("combined")
    );
    assert!(
        api.runtime
            .extension_tool_executor("test", "combined")
            .is_some()
    );
}

#[test]
fn typed_result_round_trip_preserves_nested_calls() {
    let mut result = AgentToolResult::text("done");
    result.details = JsonValue::from(7u64);
    result.nested_calls = Some(maho_ai::types::NestedToolCalls {
        calls: vec![maho_ai::types::NestedToolCallRecord {
            id: "nested-call".into(),
            name: "read".into(),
            arguments: Some(serde_json::Map::new()),
            arguments_bytes: Some(2),
            status: maho_ai::types::NestedToolCallStatus::Ok,
            duration_ms: Some(3),
            error: None,
        }],
        complete: true,
    });

    let typed = TypedAgentToolResult::<u64>::from_agent_result(&result).unwrap();
    assert_eq!(typed.nested_calls, result.nested_calls);
    assert_eq!(
        typed.into_agent_result().unwrap().nested_calls,
        result.nested_calls
    );

    result.nested_calls = None;
    let typed = TypedAgentToolResult::<u64>::from_agent_result(&result).unwrap();
    assert_eq!(typed.into_agent_result().unwrap().nested_calls, None);
}

#[test]
fn typed_result_renderer_receives_decoded_details_and_result_metadata() {
    let renderer = typed_tool_result_renderer(Arc::new(
        |result: &TypedAgentToolResult<u64>,
         _,
         _,
         context: &mut ToolRenderContext<usize, String>| {
            assert_eq!(result.terminate, Some(true));
            context.state += 1;
            Box::new(FactoryComponent(format!(
                "{}:{}",
                result.details, context.state
            )))
        },
    ));
    let context = ToolRenderContext {
        args: String::new(),
        tool_call_id: "call".into(),
        invalidate: std::rc::Rc::new(|| {}),
        last_component: None,
        state: 0,
        cwd: "/tmp".into(),
        execution_started: true,
        args_complete: true,
        is_partial: false,
        expanded: false,
        show_images: false,
        image_protocol: None,
        is_error: false,
        has_result: Some(true),
        spinner_frame: None,
    };
    let mut session = ToolRendererSession {
        renderers: Arc::new(ToolRenderers {
            render_call: None,
            render_result: Some(renderer),
        }),
        context,
    };
    let mut result = AgentToolResult::text("done");
    result.details = JsonValue::from(7u64);
    result.terminate = Some(true);
    assert_eq!(
        session
            .render_result(&result, &Theme::default(), 80)
            .unwrap(),
        ["7:1"]
    );
    assert_eq!(
        session
            .render_result(&result, &Theme::default(), 80)
            .unwrap(),
        ["7:2"]
    );
    result.details = JsonValue::Null;
    assert!(TypedAgentToolResult::<u64>::from_agent_result(&result).is_err());
}

#[test]
fn typed_renderer_slots_keep_call_and_result_components_separate() {
    let renderers = Arc::new(ToolRenderers {
        render_call: Some(Arc::new(
            |_: &String, _: &Theme, context: &mut ToolRenderContext<usize, String>| {
                if let Some(component) = &mut context.last_component {
                    assert_eq!(component.render(80), ["call"]);
                }
                context.state += 1;
                Box::new(FactoryComponent("call".into())) as Box<dyn Component>
            },
        ) as ToolCallRenderer<usize, String>),
        render_result: Some(Arc::new(
            |_: &AgentToolResult,
             _: ToolRenderResultOptions,
             _: &Theme,
             context: &mut ToolRenderContext<usize, String>| {
                if let Some(component) = &mut context.last_component {
                    assert_eq!(component.render(80), ["result"]);
                }
                context.state += 1;
                Box::new(FactoryComponent("result".into())) as Box<dyn Component>
            },
        ) as ToolResultRenderer<usize, String>),
    });
    let context = ToolRenderContext {
        args: "input".into(),
        tool_call_id: "call".into(),
        invalidate: std::rc::Rc::new(|| {}),
        last_component: None,
        state: 0,
        cwd: "/tmp".into(),
        execution_started: true,
        args_complete: true,
        is_partial: false,
        expanded: false,
        show_images: false,
        image_protocol: None,
        is_error: false,
        has_result: None,
        spinner_frame: None,
    };
    let mut slots = ToolRendererSession { renderers, context }.into_slots();
    for _ in 0..2 {
        assert_eq!(slots.render_call(&Theme::default(), 80).unwrap(), ["call"]);
        assert_eq!(
            slots
                .render_result(&AgentToolResult::text("done"), &Theme::default(), 80)
                .unwrap(),
            ["result"]
        );
    }
    assert_eq!(slots.session.context.state, 4);
}

#[test]
fn mcp_numeric_options_reject_nonfinite_values_even_when_disabled() {
    let mut api = api(ExtensionRuntime::default());
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let error = api
            .try_register_mcp_server(
                "invalid",
                McpServerDeclaration {
                    enabled: Some(false),
                    request_timeout_ms: Some(value),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(error.message.contains("requestTimeoutMs"));
    }
    api.try_register_mcp_server(
        "valid",
        McpServerDeclaration {
            enabled: Some(false),
            request_timeout_ms: Some(-1.0),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(api.registered.mcp_servers.len(), 1);
}

#[test]
fn invalid_registration_bus_cannot_emit_subscribe_or_clear_shared_handlers() {
    let events = EventBus::default();
    let failed = events.registration_scope();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = calls.clone();
    let _subscription = events.on(
        "shared",
        Arc::new(move |_| {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }),
    );
    failed.invalidate_registration();
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || failed.emit("shared", &JsonValue::Null)
        ))
        .is_err()
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    let late_calls = calls.clone();
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| failed.on(
            "shared",
            Arc::new(move |_| {
                late_calls.fetch_add(10, std::sync::atomic::Ordering::SeqCst);
            })
        )))
        .is_err()
    );
    failed.clear();
    events.emit("shared", &JsonValue::Null);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A UI context that implements only the required surface and takes every default, so it exercises
/// the `ExtensionUi::request_render` default rather than an override.
struct DefaultUi;
impl ExtensionUi for DefaultUi {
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
        Box::pin(async { Err(ExtensionFailure::new("custom UI is not available")) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

#[test]
fn extension_ui_default_request_render_reports_unavailable_capability() {
    let failure = DefaultUi
        .request_render()
        .expect_err("a context with no repaint path must not report success");
    assert!(
        !failure.message.is_empty(),
        "the unavailable reason must be carried on the failure"
    );
}

#[test]
fn background_task_status_serde_roundtrip_preserves_counts() {
    let status = BackgroundTaskStatus {
        running: 2,
        completed: 5,
        total: 10,
        queued: 1,
        paused: 1,
        failed: 1,
    };
    let json = serde_json::to_string(&status).expect("serialize");
    let parsed: BackgroundTaskStatus = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(parsed, status);
    assert!(!parsed.is_empty());
    assert!(!parsed.is_cleared());
    let empty = BackgroundTaskStatus::default();
    assert!(empty.is_empty());
    assert!(empty.is_cleared());
}

#[test]
fn get_mcp_servers_and_unregister_mcp_server_reflect_live_state() {
    let runtime = ExtensionRuntime::default();
    let mut first = ExtensionApi::new(
        LoadedExtension::new("first", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime.clone(),
    );
    let mut second = ExtensionApi::new(
        LoadedExtension::new("second", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime,
    );
    first.register_mcp_server(
        "alpha",
        McpServerDeclaration {
            command: Some("npx".into()),
            ..Default::default()
        },
    );
    second.register_mcp_server(
        "beta",
        McpServerDeclaration {
            url: Some("https://example.com/mcp".into()),
            ..Default::default()
        },
    );
    let names: Vec<String> = first
        .get_mcp_servers()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, vec!["alpha", "beta"]);
    first.unregister_mcp_server("alpha");
    let names: Vec<String> = second
        .get_mcp_servers()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, vec!["beta"]);
}

#[test]
fn extension_side_filters_handlers_and_tools_by_profile_side() {
    let profile = ExtensionSessionProfile {
        side: Some(ExtensionSide::Hand),
        ..Default::default()
    };
    let mut api = ExtensionApi::new(
        LoadedExtension::new("ext", "/tmp".into(), SourceInfo::default()),
        profile,
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    let handler: ExtensionHandler = Arc::new(|_, _| Box::pin(async { Ok(EventResult::None) }));
    api.on_with_options(
        EventKind::TurnStart,
        handler.clone(),
        ExtensionHandlerOptions {
            runs: Some(ExtensionSide::Brain),
            ..Default::default()
        },
    );
    api.on_with_options(
        EventKind::TurnEnd,
        handler.clone(),
        ExtensionHandlerOptions {
            runs: Some(ExtensionSide::Hand),
            ..Default::default()
        },
    );
    api.on_with_options(
        EventKind::AgentStart,
        handler,
        ExtensionHandlerOptions::default(),
    );
    assert!(!api.registered.handlers.contains_key(&EventKind::TurnStart));
    assert_eq!(api.registered.handlers[&EventKind::TurnEnd].len(), 1);
    assert_eq!(api.registered.handlers[&EventKind::AgentStart].len(), 1);

    let execute: maho_tools::definition::ToolExecutor =
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) }));
    api.try_register_tool_with_runs(
        ToolDefinition::new(
            "brain_only",
            "brain_only",
            JsonValue::Object(Default::default()),
            execute.clone(),
        ),
        Some(ExtensionSide::Brain),
    )
    .unwrap();
    api.try_register_tool_with_runs(
        ToolDefinition::new(
            "hand_ok",
            "hand_ok",
            JsonValue::Object(Default::default()),
            execute,
        ),
        Some(ExtensionSide::Hand),
    )
    .unwrap();
    let tool_names: Vec<&str> = api
        .registered
        .tools
        .iter()
        .map(|t| t.definition.name.as_str())
        .collect();
    assert_eq!(tool_names, vec!["hand_ok"]);
}

#[test]
fn context_entry_ids_realign_the_same_before_and_after_the_first_read() {
    let user = |text: &str| {
        AgentMessage::Llm(Message::User(UserMessage {
            details: None,
            content: UserContent::Text(text.into()),
            timestamp: 1,
        }))
    };
    let original = vec![user("a"), user("b"), user("c")];
    let first = vec![user("a"), user("x"), user("c"), user("d")];
    let second = vec![user("a"), user("x")];
    let stamps = vec![Some("e1".to_owned()), Some("e2".to_owned())];

    let mut deferred = ContextEntryIds::new(stamps.clone());
    deferred.replace(original.clone(), &first);
    deferred.replace(first.clone(), &second);

    let mut early = ContextEntryIds::new(stamps);
    assert_eq!(
        early.get(&original),
        [Some("e1".to_owned()), Some("e2".to_owned()), None]
    );
    early.replace(original, &first);
    early.replace(first, &second);

    assert_eq!(deferred.get(&second), [Some("e1".to_owned()), None]);
    assert_eq!(early.get(&second), deferred.get(&second));
    assert!(
        ContextEntryIds::default()
            .get(&second)
            .iter()
            .all(Option::is_none)
    );
}

struct HistorySession(Vec<SessionEntry>);
impl ToolSessionManager for HistorySession {
    fn session_id(&self) -> &str {
        "history"
    }
    fn session_file(&self) -> Option<&std::path::Path> {
        None
    }
}
impl SessionManager for HistorySession {
    fn get_entries(&self) -> Vec<SessionEntry> {
        self.0.clone()
    }
    fn get_branch(&self) -> Vec<SessionEntry> {
        self.0.clone()
    }
    fn get_leaf_id(&self) -> Option<String> {
        None
    }
    fn get_session_name(&self) -> Option<String> {
        None
    }
}

#[test]
fn for_each_entry_where_visits_the_kept_entries_of_for_each_entry_in_order() {
    let entry = |id: &str, data: JsonValue| SessionEntry {
        id: id.into(),
        parent_id: None,
        timestamp: String::new(),
        kind: data["type"].as_str().unwrap_or_default().into(),
        data,
    };
    let session = HistorySession(vec![
        entry(
            "a",
            serde_json::json!({"type": "message", "message": {"role": "user"}}),
        ),
        entry(
            "b",
            serde_json::json!({"type": "custom", "customType": "x"}),
        ),
        entry(
            "c",
            serde_json::json!({"type": "message", "message": {"role": "assistant"}}),
        ),
        entry(
            "d",
            serde_json::json!({"type": "message", "message": {"role": "user"}}),
        ),
    ]);
    let keep = |data: &JsonValue| data["message"]["role"] == "user";
    let mut kept = Vec::new();
    session.for_each_entry_where(&keep, &mut |entry| kept.push(entry));
    let mut all = Vec::new();
    session.for_each_entry(&mut |entry| all.push(entry));
    let expected = all
        .into_iter()
        .filter(|entry| keep(&entry.data))
        .collect::<Vec<_>>();
    assert_eq!(kept, expected);
    assert_eq!(
        kept.iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>(),
        ["a", "d"]
    );
}

#[test]
fn contains_resident_token_finds_a_token_at_any_depth() {
    let token = format!("{RESIDENT_STRING_PREFIX}abc");
    assert!(contains_resident_token(
        &serde_json::json!({"a": [1, {"b": token}]})
    ));
    assert!(!contains_resident_token(
        &serde_json::json!({"a": [1, {"b": "senpi-resident-string:v1:abc"}], RESIDENT_STRING_PREFIX: 1})
    ));
}
