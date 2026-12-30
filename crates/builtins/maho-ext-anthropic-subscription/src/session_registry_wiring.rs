use crate::session_stream::SessionRegistry;
use maho_ext_api::{EventKind, EventResult, ExtensionApi, ExtensionEvent, SessionCompactEvent};
use std::sync::Arc;

pub fn register(api: &mut ExtensionApi, registry: Arc<tokio::sync::Mutex<SessionRegistry>>) {
    let boundary = Arc::new(std::sync::Mutex::new(
        crate::session_commit_boundary::AssistantCommitBoundary::default(),
    ));
    // Latest resident streamed assistant per session; serialized and hashed once at MessageEnd instead of per delta.
    let provider_final = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<
        String,
        maho_ext_api::AgentMessage,
    >::new()));
    for kind in [
        EventKind::SessionStart,
        EventKind::SessionCompact,
        EventKind::SessionTree,
        EventKind::ModelSelect,
        EventKind::ThinkingLevelSelect,
        EventKind::SessionShutdown,
        EventKind::SessionExtensionsRemoved,
        EventKind::MessageUpdate,
        EventKind::MessageEnd,
    ] {
        let registry = registry.clone();
        let boundary = boundary.clone();
        let provider_final = provider_final.clone();
        let runtime = api.runtime.clone();
        let cwd = api.cwd.clone();
        let profile = api.profile.clone();
        api.on(kind, Arc::new(move |event, ctx| {
            let registry = registry.clone(); let boundary = boundary.clone(); let provider_final = provider_final.clone();
            let runtime = runtime.clone(); let cwd = cwd.clone(); let profile = profile.clone(); Box::pin(async move {
                runtime.assert_active()?;
                let session = ctx.session_manager.session_id().to_owned();
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_millis() as u64;
                let mut registry = registry.lock().await;
                // senpi#1975: the diverged path of a rewrite this MessageEnd recorded, persisted on its invalidation entry.
                let mut rewritten_path: Option<String> = None;
                runtime.assert_active()?;
                match event {
                    ExtensionEvent::SessionStart(event) if event.reason != maho_ext_api::SessionReason::Reload => {
                        registry.bindings.forget(&session); registry.bindings.remember_invalidation(&session, None);
                        if let Some(path) = ctx.session_manager.session_file() {
                            if event.reason == maho_ext_api::SessionReason::Fork {
                                crate::session_binding_store::delete_binding(path).map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))?;
                                registry.bindings.remember_invalidation(&session, Some("fork"));
                            } else if event.reason != maho_ext_api::SessionReason::New {
                                let mut newest_invalidation: Option<Option<String>> = None;
                                ctx.session_manager.visit_branch_unmaterialized(&mut |entry| {
                                    if entry["type"] == "custom"
                                        && entry["customType"]
                                            == crate::session_binding::BINDING_ENTRY_TYPE
                                    {
                                        let reason = if entry["data"]["invalidated"] == true {
                                            entry["data"]["reason"].as_str().map(str::to_owned)
                                        } else {
                                            None
                                        };
                                        newest_invalidation = Some(reason);
                                    }
                                });
                                let invalidation = newest_invalidation.flatten();
                                registry
                                    .bindings
                                    .remember_invalidation(&session, invalidation.as_deref());
                                if let Some(stored) = crate::session_binding_store::read_binding(path).map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))? {
                                    let binding = if stored.session_id == session {
                                        let marker_id = stored.marker_entry_id.clone();
                                        let (_, tail) = ctx.session_manager.get_branch_tail(0, &mut |entry| {
                                            entry["id"].as_str() == Some(marker_id.as_str())
                                        });
                                        let branch: Vec<_> = tail.into_iter().map(|entry| { let mut value = entry.data; value["id"] = serde_json::json!(entry.id); value["type"] = serde_json::json!(entry.kind); value }).collect();
                                        crate::session_binding::binding_from_stored_branch(&branch, &stored)
                                    } else {
                                        None
                                    };
                                    if let Some(binding) = binding { registry.bindings.remember(&session, &binding); }
                                    else { crate::session_binding_store::delete_binding(path).map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))?; }
                                }
                            }
                        }
                    },
                    ExtensionEvent::SessionCompact(SessionCompactEvent::Accepted { .. }) => {
                        crate::sent_once::forget_claude_code_ownership(&session);
                        crate::session_entry_annotations::annotate_pending_fork(registry.entries.get_mut(&session), "compaction", None, now);
                        registry.bindings.forget(&session); registry.bindings.remember_invalidation(&session, Some("compaction"));
                    },
                    ExtensionEvent::SessionTree { old_leaf_id: Some(old), new_leaf_id: Some(new), .. } => {
                        crate::session_entry_annotations::annotate_branch_info(registry.entries.get_mut(&session), &crate::session_entry_annotations::SessionBranchInfo { old_leaf_id: old.clone(), new_leaf_id: new.clone() }, now);
                        registry.bindings.forget(&session); registry.bindings.remember_invalidation(&session, Some("tree_changed"));
                    },
                    ExtensionEvent::ModelSelect(event) => {
                        if event.model.provider == "anthropic-subscription" {
                            if !crate::session_entry_annotations::switch_entry_model(registry.entries.get_mut(&session), &event.model.id, &crate::context_window::sdk_model_id_now(&event.model.id, event.model.context_window), now).await.map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))? { registry.close(&session).await.map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))?; }
                        } else { registry.close(&session).await.map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))?; }
                    },
                    ExtensionEvent::ThinkingLevelSelect { .. } | ExtensionEvent::SessionShutdown(_) => { registry.close(&session).await.map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))?; },
                    ExtensionEvent::SessionExtensionsRemoved { .. } => { registry.close(&session).await.map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))?; registry.bindings.forget(&session); registry.bindings.remember_invalidation(&session, Some("extensions_removed")); },
                    ExtensionEvent::MessageUpdate { message, .. } => {
                        if let maho_ext_api::AgentMessage::Llm(maho_ai::types::Message::Assistant(assistant)) = message
                            && assistant.api == "claude-sdk-oauth" && assistant.provider == "anthropic-subscription"
                            && registry.entries.get(&session).is_some_and(|entry| assistant.model == entry.model_id) { provider_final.lock().expect("provider final").insert(session.clone(), message.clone()); }
                    },
                    ExtensionEvent::MessageEnd { message } => {
                        let streamed = provider_final.lock().expect("provider final").remove(&session);
                        if let Some(streamed) = streamed { boundary.lock().expect("boundary").capture_provider_final(&session, &serde_json::to_value(&streamed).expect("message")); }
                        if message.as_assistant().is_some() {
                            let message = serde_json::to_value(message).expect("message");
                            if crate::session_commit_boundary::is_terminal_failure(&message) { boundary.lock().expect("boundary").forget(&session); }
                            else if let Some(model) = registry.entries.get(&session).map(|entry| entry.model_id.clone()).or_else(|| registry.bindings.get(&session).map(|binding| binding.model_id)) {
                                let committed = boundary.lock().expect("boundary").commit(&session, &message, &model);
                                if committed.outcome == crate::session_commit_boundary::AssistantCommitOutcome::Rewritten {
                                    crate::session_entry_annotations::annotate_pending_fork(registry.entries.get_mut(&session), "assistant_rewritten", committed.diverged_path.as_deref(), now);
                                    registry.bindings.forget(&session); registry.bindings.remember_invalidation(&session, Some("assistant_rewritten"));
                                    rewritten_path = committed.diverged_path;
                                }
                            }
                        }
                    },
                    _ => {},
                }
                let invalidation = match event {
                    ExtensionEvent::SessionCompact(SessionCompactEvent::Accepted { .. }) => Some("compaction"),
                    ExtensionEvent::SessionTree { old_leaf_id: Some(_), new_leaf_id: Some(_), .. } => Some("tree_changed"),
                    ExtensionEvent::SessionExtensionsRemoved { .. } => Some("extensions_removed"),
                    ExtensionEvent::MessageEnd { .. } => registry.bindings.invalidation_reason(&session).filter(|reason| *reason == "assistant_rewritten"),
                    _ => None,
                };
                if let Some(reason) = invalidation {
                    let api = ExtensionApi::new(maho_ext_api::LoadedExtension::new("session-registry", cwd, Default::default()), profile, Default::default(), runtime);
                    let mut record = serde_json::json!({"schemaVersion":2,"invalidated":true,"reason":reason});
                    if reason == "assistant_rewritten" && let Some(path) = &rewritten_path { record["divergedPath"] = serde_json::json!(path); }
                    api.append_entry(crate::session_binding::BINDING_ENTRY_TYPE, Some(record))?;
                    if let Some(path) = ctx.session_manager.session_file() { crate::session_binding_store::delete_binding(path).map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))?; }
                }
                Ok(EventResult::None)
            })
        }));
    }
}
