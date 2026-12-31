//! Port of senpi extensions/runner.ts dispatch, using native static registration.
pub type LifecycleAttentionCallback = Arc<std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;
use maho_ext_api::*;
pub type PromptStartObserver<'a> =
    dyn Fn(&str, &str, &str, Option<&[DynamicSystemPromptPart]>) + Send + Sync + 'a;
#[path = "handler_budget.rs"]
pub mod handler_budget;
#[path = "shutdown_quit_budget.rs"]
pub mod shutdown_quit_budget;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

struct GatedActions {
    inner: Arc<dyn ExtensionActions>,
    gate: Arc<crate::session_start_turn_gate::SessionStartTurnGate>,
}
impl ExtensionActions for GatedActions {
    fn send_message(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        if options.trigger_turn {
            let inner = Arc::clone(&self.inner);
            self.gate
                .admit(Box::new(move || inner.send_message(message, options)))
        } else {
            self.inner.send_message(message, options)
        }
    }
    fn continue_interrupted_turn(&self, message: CustomMessage) -> Result<(), ExtensionFailure> {
        let inner = Arc::clone(&self.inner);
        self.gate
            .admit(Box::new(move || inner.continue_interrupted_turn(message)))
    }
    fn send_user_message(
        &self,
        content: UserMessageContent,
        options: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        self.inner.send_user_message(content, options)
    }
    fn send_user_message_with_origin(
        &self,
        content: UserMessageContent,
        options: SendUserMessageOptions,
        origin: InputOrigin,
    ) -> Result<(), ExtensionFailure> {
        self.inner
            .send_user_message_with_origin(content, options, origin)
    }
    fn append_entry(
        &self,
        custom_type: &str,
        data: Option<JsonValue>,
    ) -> Result<(), ExtensionFailure> {
        self.inner.append_entry(custom_type, data)
    }
    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        self.inner.get_all_tools()
    }
    fn excluded_tool_names(&self) -> Result<Vec<String>, ExtensionFailure> {
        self.inner.excluded_tool_names()
    }
    fn lifecycle(&self) -> Result<Arc<dyn LifecycleApi>, ExtensionFailure> {
        self.inner.lifecycle()
    }
    fn send_itemized_message(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
        items: Vec<SendMessageItem>,
    ) -> ExtensionFuture<'_, Option<Vec<SendMessageReceipt>>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let inner = Arc::clone(&self.inner);
        let trigger_turn = options.trigger_turn;
        let start: crate::session_start_turn_gate::TurnStart = Box::new(move || {
            tokio::spawn(async move {
                let result = inner.send_itemized_message(message, options, items).await;
                let _receiver_dropped = tx.send(result);
            });
            Ok(())
        });
        let admitted = if trigger_turn {
            self.gate.admit(start)
        } else {
            start()
        };
        Box::pin(async move {
            admitted?;
            rx.await
                .map_err(|_| ExtensionFailure::new("Itemized admission was cancelled"))?
        })
    }
    fn arm_tool_barrier(&self, spec: JsonValue) -> Result<(), ExtensionFailure> {
        self.inner.arm_tool_barrier(spec)
    }
    fn release_tool_barrier(&self, id: &str) -> Result<bool, ExtensionFailure> {
        self.inner.release_tool_barrier(id)
    }
    fn relocation_offered(&self) -> Result<bool, ExtensionFailure> {
        self.inner.relocation_offered()
    }
    fn relocation_targets(&self) -> ExtensionFuture<'_, JsonValue> {
        self.inner.relocation_targets()
    }
    fn request_relocation(&self, request: JsonValue) -> ExtensionFuture<'_, JsonValue> {
        self.inner.request_relocation(request)
    }
    fn redact_for_upload(&self, text: &str, literals: &[String]) -> Option<UploadRedaction> {
        self.inner.redact_for_upload(text, literals)
    }
    fn host_version(&self) -> Option<String> {
        self.inner.host_version()
    }
    fn get_subscription_limits(&self) -> Vec<AccountLimits> {
        self.inner.get_subscription_limits()
    }
    fn on_subscription_limits(
        &self,
        listener: SubscriptionLimitsListener,
    ) -> Option<UiUnsubscribe> {
        self.inner.on_subscription_limits(listener)
    }
    fn send_message_with_receipt(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<MessageDeliveryReceipt, ExtensionFailure> {
        if !options.trigger_turn {
            return self.inner.send_message_with_receipt(message, options);
        }
        // senpi gates `sendMessage` on `triggerTurn` (`runner.ts:647-650`), so the receipt variant
        // must hold the turn too. The receipt settles from wherever the admitted send lands.
        let receipt = MessageDeliveryReceipt::pending();
        let settled = receipt.clone();
        let inner = Arc::clone(&self.inner);
        self.gate.admit(Box::new(move || {
            match inner.send_message_with_receipt(message, options) {
                Ok(actual) => {
                    actual.on_settled(move |outcome| match outcome {
                        Ok(()) => settled.resolve_delivered(),
                        Err(reason) => settled.resolve_failed(reason),
                    });
                    Ok(())
                }
                Err(error) => {
                    settled.resolve_failed(error.message.clone());
                    Err(error)
                }
            }
        }))?;
        Ok(receipt)
    }
}

pub type ErrorListener = Arc<dyn Fn(&ExtensionError) + Send + Sync>;
pub type HookObserver = Arc<dyn Fn(&ToolHookLifecycleEvent) + Send + Sync>;
pub type WarningListener = Arc<dyn Fn(&str) + Send + Sync>;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinShortcut {
    pub keybinding: String,
    pub restrict_override: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortcutDiagnostic {
    pub message: String,
    pub path: String,
}
#[derive(Debug)]
pub struct OwnedContextDispatchError {
    pub messages: Vec<AgentMessage>,
    pub error: ExtensionFailure,
}
struct HookRun {
    event: ToolHookLifecycleEvent,
    state: Arc<std::sync::Mutex<(bool, String)>>,
}
struct ReloadRequest {
    result: std::sync::Mutex<Option<Result<(), ExtensionFailure>>>,
    ready: tokio::sync::Notify,
}
type ReloadState = Arc<std::sync::Mutex<Option<Arc<ReloadRequest>>>>;
struct CommandActions {
    inner: Arc<dyn ExtensionCommandContextActions>,
    reload: ReloadState,
    /// The models-only slot: separate from `reload` so a catalog refresh never waits on (or is
    /// answered by) a full reload that rebuilds the runtime.
    models_reload: ReloadState,
    runtime: ExtensionRuntime,
    replaced: Arc<std::sync::atomic::AtomicBool>,
}
impl ExtensionCommandContextActions for CommandActions {
    fn wait_for_idle(&self) -> ExtensionFuture<'_, ()> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            self.inner.wait_for_idle().await?;
            self.runtime.assert_active()
        })
    }
    fn new_session(
        &self,
        options: NewSessionOptions,
    ) -> ExtensionFuture<'_, SessionNavigationResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self.inner.new_session(options).await?;
            if !result.cancelled {
                self.replaced
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(result)
        })
    }
    fn fork<'a>(
        &'a self,
        entry_id: &'a str,
        options: ForkOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self.inner.fork(entry_id, options).await?;
            if !result.cancelled {
                self.replaced
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(result)
        })
    }
    fn navigate_tree<'a>(
        &'a self,
        target_id: &'a str,
        options: ExtensionTreeNavigationOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self.inner.navigate_tree(target_id, options).await?;
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
    fn edit_assistant_message<'a>(
        &'a self,
        entry_id: &'a str,
        text: &'a str,
        options: EditMessageOptions,
    ) -> ExtensionFuture<'a, EditMessageResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self
                .inner
                .edit_assistant_message(entry_id, text, options)
                .await?;
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
    fn edit_user_message<'a>(
        &'a self,
        entry_id: &'a str,
        text: &'a str,
        options: EditMessageOptions,
    ) -> ExtensionFuture<'a, EditMessageResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self
                .inner
                .edit_user_message(entry_id, text, options)
                .await?;
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
    fn switch_session<'a>(
        &'a self,
        path: &'a str,
        options: SwitchSessionOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self.inner.switch_session(path, options).await?;
            if !result.cancelled {
                self.replaced
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(result)
        })
    }
    fn reload(&self) -> ExtensionFuture<'_, ()> {
        let actions = self.inner.clone();
        Box::pin(async move {
            self.runtime.assert_active()?;
            coalesced_reload(
                self.reload.clone(),
                Box::pin(async move { actions.reload().await }),
            )
            .await?;
            self.replaced
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
    }
    fn reload_models(&self) -> ExtensionFuture<'_, ()> {
        let actions = self.inner.clone();
        Box::pin(async move {
            self.runtime.assert_active()?;
            // The runtime survives a catalog reload, so `replaced` stays clear: the command's own
            // runtime is still the live one and the caller keeps using it.
            coalesced_reload(
                self.models_reload.clone(),
                Box::pin(async move { actions.reload_models().await }),
            )
            .await?;
            self.runtime.assert_active()
        })
    }
}
async fn coalesced_reload(
    state: ReloadState,
    mut operation: ExtensionFuture<'static, ()>,
) -> Result<(), ExtensionFailure> {
    let scope = maho_ai::node::provider_scope::active_provider_scope();
    if scope
        .as_ref()
        .is_some_and(|scope| scope.state() == maho_ai::node::provider_scope::ScopeState::Closed)
    {
        return Err(ExtensionFailure::new(
            maho_ai::node::provider_scope::ProviderScopeError::Closed.to_string(),
        ));
    }
    let request = {
        let mut current = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(request) = current.as_ref() {
            Arc::clone(request)
        } else {
            let request = Arc::new(ReloadRequest {
                result: std::sync::Mutex::new(None),
                ready: tokio::sync::Notify::new(),
            });
            *current = Some(Arc::clone(&request));
            let state = state.clone();
            let pending = request.clone();
            // JS starts reloadHandler synchronously up to its first await. Do not
            // move that admission into a later task behind an incoming prompt.
            let started = operation
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()));
            tokio::spawn(async move {
                let result = match started {
                    std::task::Poll::Ready(result) => result,
                    std::task::Poll::Pending => match &scope {
                        Some(scope) => {
                            match maho_ai::node::provider_scope::run_with_provider_scope_async(
                                scope, operation,
                            )
                            .await
                            {
                                Ok(result) => result,
                                Err(error) => Err(ExtensionFailure::new(error.to_string())),
                            }
                        }
                        None => operation.await,
                    },
                };
                *pending
                    .result
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
                *state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                pending.ready.notify_waiters();
            });
            request
        }
    };
    loop {
        let notified = request.ready.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(result) = request
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return result;
        }
        notified.await;
    }
}
tokio::task_local! {
    /// The extension path whose own provider hook must be skipped while it prepares a provider
    /// request. Upstream threads `excludeBeforeProviderRequestExtensionPath` per `createContext`
    /// call; here it travels in a task-local so `ctx.session_manager` stays one stable adapter.
    static PROVIDER_EXCLUDE_PATH: Option<String>;
}
/// The message of a caught listener panic (`error instanceof Error ? error.message : String(error)`).
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(failure) = payload.downcast_ref::<ExtensionFailure>() {
        failure.message.clone()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else {
        "user activity listener panicked".to_owned()
    }
}
/// The messages of a Context event; consuming the event releases its pinned original first.
fn context_event_messages(event: ExtensionEvent) -> Vec<AgentMessage> {
    match event {
        ExtensionEvent::Context { messages, .. } => messages,
        _ => Vec::new(),
    }
}
/// Wrap a dispatch handler so its invocation carries the per-extension provider-exclusion path.
/// Every dispatch site iterates `handlers()`, so this single wrapper keeps the path available
/// without allocating a fresh `ctx.session_manager` per dispatch.
///
/// The path is scoped to the handler future, so `ctx.prepare_provider_request` awaited inside a
/// handler resolves the same exclusion upstream captures in the `createContext` closure. A handler
/// that hands `ctx` to a `tokio::spawn` and calls `prepare_provider_request` there loses the path
/// (task-locals do not cross spawns); that is benign only while the owning extension registers no
/// `context`/`before_provider_request` handler (the sole spawn caller, cache-keepalive, registers
/// neither; compaction calls it in-task). See the runner evidence note.
fn with_provider_exclude_path(path: String, handler: ExtensionHandler) -> ExtensionHandler {
    Arc::new(move |event, context| {
        let handler = handler.clone();
        let path = path.clone();
        let mut future = Box::pin(PROVIDER_EXCLUDE_PATH.scope(Some(path), handler(event, context)));
        // A handler still running across a session replacement touches its now-stale ctx, which
        // panics with an `ExtensionFailure` (senpi throws the same error). Surface it as that
        // handler's error instead of unwinding through the UI runtime and aborting the process.
        Box::pin(std::future::poll_fn(
            move |cx| match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(poll) => poll,
                Err(payload) => match payload.downcast::<ExtensionFailure>() {
                    Ok(failure) => std::task::Poll::Ready(Err(*failure)),
                    Err(payload) => std::panic::resume_unwind(payload),
                },
            },
        ))
    })
}
struct ContextSessionManager {
    session: Arc<dyn SessionManager>,
    actions: Arc<dyn ExtensionContextActions>,
    runtime: ExtensionRuntime,
    reload: ReloadState,
    models_reload: ReloadState,
    provider_runner: Option<ExtensionRunner>,
    /// The runner's error listeners, for failures raised outside a dispatch (`runner.emitError`).
    errors: ErrorListener,
}
impl ContextSessionManager {
    fn active(&self) {
        if let Err(error) = self.runtime.assert_active() {
            std::panic::panic_any(error);
        }
    }
}
impl ExtensionKernelTools for ContextSessionManager {
    fn invoke_scope(&self) -> bool {
        if self.runtime.assert_active().is_err() {
            return false;
        }
        let current = crate::kernel_tools_context::current_kernel_tools();
        current
            .as_deref()
            .or_else(|| self.actions.kernel_tools())
            .is_some_and(|tools| tools.invoke_scope())
    }
    fn describe<'a>(&'a self, names: &'a [String]) -> ExtensionFuture<'a, JsonValue> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let current = crate::kernel_tools_context::current_kernel_tools();
            let tools = current
                .as_deref()
                .or_else(|| self.actions.kernel_tools())
                .ok_or_else(|| {
                    ExtensionFailure::new("Kernel tools are not available outside an invocation")
                })?;
            let result = tools.describe(names).await?;
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
    fn invoke(
        &self,
        request: KernelToolInvokeRequest,
        options: KernelToolInvokeOptions,
    ) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let current = crate::kernel_tools_context::current_kernel_tools();
            let tools = current
                .as_deref()
                .or_else(|| self.actions.kernel_tools())
                .ok_or_else(|| {
                    ExtensionFailure::new("Kernel tools are not available outside an invocation")
                })?;
            let result = tools.invoke(request, options).await?;
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
}
impl ToolSessionManager for ContextSessionManager {
    fn session_id(&self) -> &str {
        self.active();
        self.session.session_id()
    }
    fn session_file(&self) -> Option<&std::path::Path> {
        self.active();
        self.session.session_file()
    }
}
impl SessionManager for ContextSessionManager {
    fn get_session_dir(&self) -> Option<std::path::PathBuf> {
        self.active();
        self.session.get_session_dir()
    }
    fn get_entries(&self) -> Vec<SessionEntry> {
        self.active();
        self.session.get_entries()
    }
    // PERF-DIVERGENCE(runner.ts): upstream's `runner.sessionManager` is the host session object
    // itself; this adapter forwards every overridable read so the host's cheap answers are used
    // instead of the trait defaults that copy `get_entries()` / `get_branch()`.
    fn get_entries_of_kinds(&self, kinds: &[&str]) -> Vec<SessionEntry> {
        self.active();
        self.session.get_entries_of_kinds(kinds)
    }
    fn find_latest_custom_data(
        &self,
        custom_type: &str,
        pick: &mut CustomDataPick<'_>,
    ) -> Option<JsonValue> {
        self.active();
        self.session.find_latest_custom_data(custom_type, pick)
    }
    fn for_each_entry(&self, visit: &mut dyn FnMut(SessionEntry)) {
        self.active();
        self.session.for_each_entry(visit);
    }
    fn build_context_messages(&self) -> Option<Vec<JsonValue>> {
        self.active();
        self.session.build_context_messages()
    }
    fn get_branch(&self) -> Vec<SessionEntry> {
        self.active();
        self.session.get_branch()
    }
    fn has_entry(&self, id: &str) -> bool {
        self.active();
        self.session.has_entry(id)
    }
    fn reduce_history(
        &self,
        initial: JsonValue,
        reduce: &mut dyn FnMut(JsonValue, &SessionEntry) -> JsonValue,
    ) -> JsonValue {
        self.active();
        self.session.reduce_history(initial, reduce)
    }
    fn get_usage_totals(&self) -> Option<JsonValue> {
        self.active();
        self.session.get_usage_totals()
    }
    fn get_branch_tail(
        &self,
        min_entries: usize,
        satisfied: &mut dyn FnMut(&JsonValue) -> bool,
    ) -> (usize, Vec<SessionEntry>) {
        self.active();
        self.session.get_branch_tail(min_entries, satisfied)
    }
    fn get_branch_tail_where(
        &self,
        keep: &SessionEntryFilter<'_>,
        satisfied: &mut dyn FnMut(&JsonValue) -> bool,
    ) -> Vec<SessionEntry> {
        self.active();
        self.session.get_branch_tail_where(keep, satisfied)
    }
    fn get_latest_branch_entry_of_kind(&self, kind: &str) -> Option<SessionEntry> {
        self.active();
        self.session.get_latest_branch_entry_of_kind(kind)
    }
    fn visit_branch_unmaterialized(&self, visit: &mut dyn FnMut(&JsonValue)) {
        self.active();
        self.session.visit_branch_unmaterialized(visit);
    }
    fn get_context_agent_messages(&self) -> Option<Vec<AgentMessage>> {
        self.active();
        self.session.get_context_agent_messages()
    }
    fn for_each_entry_where(
        &self,
        keep: &SessionEntryFilter<'_>,
        visit: &mut dyn FnMut(SessionEntry),
    ) {
        self.active();
        self.session.for_each_entry_where(keep, visit);
    }
    fn for_each_entry_rev_where(
        &self,
        keep: &SessionEntryFilter<'_>,
        visit: &mut SessionEntryRevVisit<'_>,
    ) {
        self.active();
        self.session.for_each_entry_rev_where(keep, visit);
    }
    fn get_leaf_id(&self) -> Option<String> {
        self.active();
        self.session.get_leaf_id()
    }
    fn get_session_name(&self) -> Option<String> {
        self.active();
        self.session.get_session_name()
    }
    fn is_child_session(&self) -> bool {
        self.active();
        self.session.is_child_session()
    }
    fn fork_provenance(&self) -> Option<ForkProvenance> {
        self.active();
        self.session.fork_provenance()
    }
    fn extension_context_actions(&self) -> Option<&dyn ExtensionContextActions> {
        Some(self)
    }
}
impl ExtensionContextActions for ContextSessionManager {
    fn assert_active(&self) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()
    }
    fn set_approved_monitor_parent(
        &self,
        tool_call_id: &str,
        input: &JsonValue,
        parent: &std::path::Path,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        self.actions
            .set_approved_monitor_parent(tool_call_id, input, parent)?;
        self.runtime.assert_active()
    }
    fn take_approved_monitor_parent(
        &self,
        tool_call_id: &str,
        input: &JsonValue,
    ) -> Result<Option<std::path::PathBuf>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let parent = self
            .actions
            .take_approved_monitor_parent(tool_call_id, input)?;
        self.runtime.assert_active()?;
        Ok(parent)
    }
    fn get_model(&self) -> Option<Model> {
        self.active();
        self.actions.get_model()
    }
    fn get_service_tier(&self) -> Option<ServiceTier> {
        self.active();
        self.actions.get_service_tier()
    }
    fn get_effective_service_tier(&self) -> Option<ServiceTier> {
        self.active();
        self.actions.get_effective_service_tier()
    }
    fn apply_fast_mode(
        &self,
        enabled: bool,
        context: ExtensionContext,
    ) -> ExtensionFuture<'static, FastModeResult> {
        let actions = self.actions.clone();
        let runtime = self.runtime.clone();
        Box::pin(async move {
            runtime.assert_active()?;
            let result = actions.apply_fast_mode(enabled, context).await?;
            runtime.assert_active()?;
            Ok(result)
        })
    }
    fn get_scoped_models(&self) -> Vec<ScopedModel> {
        self.active();
        self.actions.get_scoped_models()
    }
    fn get_agent_dir(&self) -> std::path::PathBuf {
        self.active();
        self.actions.get_agent_dir()
    }
    fn is_idle(&self) -> bool {
        self.active();
        self.actions.is_idle()
    }
    fn engine_turns_held(&self) -> bool {
        self.active();
        self.actions.engine_turns_held()
    }
    fn todo_turn_end_backstop_enabled(&self) -> bool {
        self.active();
        self.actions.todo_turn_end_backstop_enabled()
    }
    fn note_held_wake(&self, source: &str) {
        self.active();
        self.actions.note_held_wake(source);
    }
    fn get_pause_state(&self) -> JsonValue {
        self.active();
        self.actions.get_pause_state()
    }
    fn fence_run(&self, run_ref: JsonValue) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        self.actions.fence_run(run_ref)
    }
    fn supports_release_run_fence(&self) -> bool {
        self.active();
        self.actions.supports_release_run_fence()
    }
    fn release_run_fence(&self, run_ref: JsonValue) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        self.actions.release_run_fence(run_ref)
    }
    fn has_queued_person_input(&self) -> bool {
        self.active();
        self.actions.has_queued_person_input()
    }

    fn offload(
        &self,
        id: &str,
        args: JsonValue,
        options: OffloadOptions,
    ) -> Option<ExtensionFuture<'_, JsonValue>> {
        self.active();
        self.actions.offload(id, args, options)
    }
    fn question_input(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        self.active();
        let inner = self.actions.question_input()?;
        let runtime = self.runtime.clone();
        Some(Arc::new(move || {
            if runtime.assert_active().is_err() {
                return;
            }
            // The answer's own send_user_message follows synchronously and takes this token at admission.
            runtime.mark_person_answer_pending();
            inner();
        }))
    }
    fn is_project_trusted(&self) -> bool {
        self.active();
        self.actions.is_project_trusted()
    }
    fn get_signal(&self) -> Option<AbortSignal> {
        self.active();
        self.actions.get_signal()
    }
    fn get_steering_signal(&self) -> Option<AbortSignal> {
        self.active();
        self.actions.get_steering_signal()
    }
    fn get_thinking_level(&self) -> Option<ThinkingLevel> {
        self.active();
        self.actions.get_thinking_level()
    }
    fn abort(&self, source: Option<AbortSource>) {
        self.active();
        self.actions.abort(source);
    }
    fn interrupt_for_stream_rule(&self, rule: &str) {
        self.active();
        self.actions.interrupt_for_stream_rule(rule);
    }
    fn has_pending_messages(&self) -> bool {
        self.active();
        self.actions.has_pending_messages()
    }
    fn request_reload(&self) -> ExtensionFuture<'_, ()> {
        let actions = self.actions.clone();
        Box::pin(async move {
            self.runtime.assert_active()?;
            coalesced_reload(
                self.reload.clone(),
                Box::pin(async move { actions.request_reload().await }),
            )
            .await?;
            self.runtime.assert_active()
        })
    }
    fn request_models_reload(&self) -> ExtensionFuture<'_, ()> {
        let actions = self.actions.clone();
        Box::pin(async move {
            self.runtime.assert_active()?;
            coalesced_reload(
                self.models_reload.clone(),
                Box::pin(async move { actions.request_models_reload().await }),
            )
            .await?;
            self.runtime.assert_active()
        })
    }
    fn is_compacting(&self) -> bool {
        self.active();
        self.actions.is_compacting()
    }
    fn get_browser_engine(&self) -> Option<&'static str> {
        self.actions.get_browser_engine()
    }
    fn check_reload_veto(&self) -> ExtensionFuture<'_, ReloadVetoDecision> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self.actions.check_reload_veto().await?;
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
    fn shutdown(&self) {
        self.active();
        self.actions.shutdown();
    }
    fn get_context_usage(&self) -> Option<ContextUsage> {
        self.active();
        self.actions.get_context_usage()
    }
    fn get_compaction_settings(&self) -> CompactionSettings {
        self.active();
        self.actions.get_compaction_settings()
    }
    fn get_resolved_compaction_settings(&self) -> Option<ResolvedCompactionSettings> {
        self.active();
        self.actions.get_resolved_compaction_settings()
    }
    fn get_compaction_preparation(&self) -> Option<CompactionPreparationDetails> {
        self.active();
        self.actions.get_compaction_preparation()
    }
    fn get_prompt_cache_safe_wait_seconds(&self) -> Option<f64> {
        self.active();
        self.actions.get_prompt_cache_safe_wait_seconds()
    }
    fn get_prompt_cache_goal_backstop_max_seconds(&self) -> f64 {
        self.active();
        self.actions.get_prompt_cache_goal_backstop_max_seconds()
    }
    fn get_prompt_cache_keep_alive_settings(&self) -> PromptCacheKeepAliveSettings {
        self.active();
        self.actions.get_prompt_cache_keep_alive_settings()
    }
    fn on_user_activity(
        &self,
        listener: maho_ext_api::UserActivityListener,
    ) -> Option<maho_ext_api::UserActivityUnsubscribe> {
        self.active();
        let extension_path = PROVIDER_EXCLUDE_PATH
            .try_with(|path| path.clone())
            .ok()
            .flatten()
            .unwrap_or_else(|| RUNTIME_EXTENSION_PATH.to_owned());
        let errors = Arc::clone(&self.errors);
        // A listener outliving its runtime (reload, shutdown) is never invoked again.
        let runtime = self.runtime.clone();
        let unsubscribe = self
            .actions
            .on_user_activity(std::sync::Arc::new(move |kind| {
                if runtime.assert_active().is_err() {
                    return;
                }
                // senpi catches a throwing listener and reports it through `runner.emitError`.
                if let Err(payload) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(kind)))
                {
                    errors(&ExtensionError {
                        extension_path: extension_path.clone(),
                        event: "user_activity".into(),
                        error: panic_message(payload.as_ref()),
                        stack: None,
                    });
                }
            }));
        // senpi `trackEventBusSubscription`: the subscription ends with this runtime.
        Some(
            self.runtime
                .track_subscription(unsubscribe.unwrap_or_else(|| Box::new(|| {}))),
        )
    }
    fn get_prompt_cache_prefix_request(
        &self,
        options: maho_ext_api::PromptCachePrefixRequestOptions,
    ) -> ExtensionFuture<'_, maho_ext_api::PromptCachePrefixResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            self.actions.get_prompt_cache_prefix_request(options).await
        })
    }
    fn get_look_at_settings(&self) -> LookAtSettings {
        self.active();
        self.actions.get_look_at_settings()
    }
    fn get_ask_user_settings(&self) -> AskUserSettings {
        self.active();
        self.actions.get_ask_user_settings()
    }
    fn get_image_settings(&self) -> ImageSettings {
        self.active();
        self.actions.get_image_settings()
    }
    fn session_settings(&self) -> &dyn ExtensionSessionSettings {
        self.active();
        self
    }
    fn compact(&self, options: CompactOptions) {
        self.active();
        self.actions.compact(options);
    }
    fn prepare_provider_request(
        &self,
        messages: Vec<AgentMessage>,
    ) -> ExtensionFuture<'_, ProviderRequestPreparation> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let exclude = PROVIDER_EXCLUDE_PATH
                .try_with(|path| path.clone())
                .ok()
                .flatten();
            let result = match &self.provider_runner {
                Some(runner) => runner.prepare_provider_request(messages, exclude).await?,
                None => self.actions.prepare_provider_request(messages).await?,
            };
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
    fn begin_compaction(&self, options: BeginCompactionOptions) -> Option<AbortSignal> {
        self.active();
        self.actions.begin_compaction(options)
    }
    fn update_compaction(&self, options: UpdateCompactionOptions) {
        self.active();
        self.actions.update_compaction(options);
    }
    fn end_compaction(&self, options: EndCompactionOptions) {
        self.active();
        self.actions.end_compaction(options);
    }
    fn get_message_revision(&self) -> u64 {
        self.active();
        self.actions.get_message_revision()
    }
    fn apply_compaction(
        &self,
        result: CompactionResult,
        options: ApplyCompactionOptions,
    ) -> ExtensionFuture<'_, ApplyCompactionResult> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            let result = self.actions.apply_compaction(result, options).await?;
            self.runtime.assert_active()?;
            Ok(result)
        })
    }
    fn get_system_prompt(&self) -> String {
        self.active();
        self.actions.get_system_prompt()
    }
    fn get_system_prompt_options(&self) -> BuildSystemPromptOptions {
        self.active();
        self.actions.get_system_prompt_options()
    }
    fn get_loaded_hook_sources(&self) -> LoadedHookSources {
        self.active();
        self.actions.get_loaded_hook_sources()
    }
    fn get_registered_mcp_servers(&self) -> Option<Vec<RegisteredMcpServerDeclaration>> {
        self.active();
        self.provider_runner
            .as_ref()
            .map(ExtensionRunner::get_registered_mcp_servers)
            .or_else(|| self.actions.get_registered_mcp_servers())
    }
    fn extension_connects_mcp_servers(&self) -> bool {
        self.active();
        self.provider_runner.as_ref().map_or_else(
            || self.actions.extension_connects_mcp_servers(),
            ExtensionRunner::extension_connects_mcp_servers,
        )
    }
    fn is_loop_remote(&self) -> bool {
        self.active();
        self.actions.is_loop_remote()
    }
    fn kernel_tools(&self) -> Option<&dyn ExtensionKernelTools> {
        self.active();
        if crate::kernel_tools_context::current_kernel_tools().is_some()
            || self.actions.kernel_tools().is_some()
        {
            Some(self)
        } else {
            None
        }
    }
}

impl ExtensionSessionSettings for ContextSessionManager {
    fn get_retry_fallback_settings(&self) -> RetryFallbackSettings {
        self.active();
        self.actions
            .session_settings()
            .get_retry_fallback_settings()
    }
    fn set_fallback_chain<'a>(
        &'a self,
        key: &'a str,
        entries: &'a [String],
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            self.actions
                .session_settings()
                .set_fallback_chain(key, entries)
                .await?;
            self.runtime.assert_active()
        })
    }
    fn remove_fallback_chain<'a>(&'a self, key: &'a str) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            self.actions
                .session_settings()
                .remove_fallback_chain(key)
                .await?;
            self.runtime.assert_active()
        })
    }
    fn set_model_fallback_enabled(&self, enabled: bool) -> ExtensionFuture<'_, ()> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            self.actions
                .session_settings()
                .set_model_fallback_enabled(enabled)
                .await?;
            self.runtime.assert_active()
        })
    }
    fn set_fallback_revert_policy(&self, policy: FallbackRevertPolicy) -> ExtensionFuture<'_, ()> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            self.actions
                .session_settings()
                .set_fallback_revert_policy(policy)
                .await?;
            self.runtime.assert_active()
        })
    }
    fn reload(&self) -> ExtensionFuture<'_, ()> {
        Box::pin(async move {
            self.runtime.assert_active()?;
            self.actions.session_settings().reload().await?;
            self.runtime.assert_active()
        })
    }
    fn get_fallback_status(&self) -> Option<RetryFallbackStatus> {
        self.active();
        self.actions.session_settings().get_fallback_status()
    }
}

#[derive(Clone)]
pub struct ExtensionRunner {
    pub extensions: Arc<Vec<LoadedExtension>>,
    pub runtime: ExtensionRuntime,
    pub events: EventBus,
    context: ExtensionContext,
    error_listeners: Vec<ErrorListener>,
    pub errors: Vec<ExtensionError>,
    pub warnings: Vec<String>,
    pub shutdown_warn_ms: u64,
    pub shutdown_timeout_ms: u64,
    hook_observer: Option<HookObserver>,
    lifecycle_attention: LifecycleAttentionCallback,
    lifecycle_human_wait: Arc<std::sync::Mutex<Option<JsonValue>>>,
    warning_listener: Option<WarningListener>,
    next_hook_index: u64,
    context_actions: Option<Arc<dyn ExtensionContextActions>>,
    reload: ReloadState,
    /// Shared by every clone, like `reload`; a recreated runner starts fresh (a models-only
    /// reload never recreates one).
    models_reload: ReloadState,
    shutdown_budget: Option<Arc<dyn Fn() -> (u64, u64) + Send + Sync>>,
    /// Total wait across every `session_shutdown` handler of a quit that exits the process (senpi#3711); 0 disables.
    shutdown_quit_budget: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    /// When the process-exit quit was requested; shared across clones so the deadline counts from the request.
    process_exit_requested_at: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    runtime_factory: Option<RuntimeFactory>,
    /// One stable `ctx.session_manager` adapter per runner (session/generation); see
    /// `create_context_for_extension`. Cleared whenever the bound context/actions change.
    context_session_manager: Arc<std::sync::Mutex<Option<Arc<dyn SessionManager>>>>,
    /// The host-bound UI and mode, shared by every clone of this runner. Upstream `createContext`
    /// reads `runner.uiContext` / `runner.mode` through live getters, so a clone taken before the
    /// host binds (e.g. the tool context factory) must still observe the later binding.
    live_bindings: Arc<std::sync::Mutex<LiveBindings>>,
    factory_context: ExtensionContext,
    /// The session-bound error listener (pinned `_extensionErrorUnsubscriber` swap in `_applyExtensionBindings`).
    session_error_listener: Option<ErrorListener>,
    handle_ledgers: crate::extension_handle_ledger::RunnerHandleLedgers,
    session_start_turns: Arc<crate::session_start_turn_gate::SessionStartTurnGate>,
    reported_child_module_replacements: Arc<std::sync::Mutex<BTreeSet<String>>>,
    /// senpi#3650 host budget for queued lifecycle and boundary event handlers (`setEventHandlerBudget`).
    event_handler_budget: Option<handler_budget::HandlerBudgetResolver>,
    handler_stall_listener: Option<handler_budget::HandlerStallListener>,
    handler_turn_scope: Option<handler_budget::HandlerTurnScope>,
    reported_invalid_handler_budget: Arc<std::sync::atomic::AtomicBool>,
    held_handler_waits: Arc<handler_budget::HeldHandlerWaits>,
    /// Shared non-cyclic state for Weak callbacks invoked through `ExtensionRuntime` (`#4438`, `#4604`).
    shared_error_sinks: Arc<std::sync::Mutex<(Vec<ErrorListener>, Option<ErrorListener>)>>,
    shared_base_context: Arc<std::sync::Mutex<ExtensionContext>>,
    shared_context_actions: Arc<std::sync::Mutex<Option<Arc<dyn ExtensionContextActions>>>>,
    login_start_guard: Arc<std::sync::Mutex<Option<ProviderLoginStartHook>>>,
    mcp_change_guard: Arc<std::sync::Mutex<Option<crate::mcp_server_registry::McpChangeListener>>>,
    // PERF-DIVERGENCE(senpi runner.ts): upstream scans every extension on every emit and wraps
    // handlers per call; this port pre-indexes static handlers by `EventKind` (already wrapped
    // with `owned_by` + `with_provider_exclude_path`), caches live merges by
    // `live_handlers_generation`, and precomputes `loaded_extension_paths` once at init.
    // `DispatchIndex::indexed_extensions` keeps `Arc::strong_count(&self.extensions) >= 2` so any
    // post-init `Arc::make_mut(&mut runner.extensions)` clones into a fresh allocation and
    // `Arc::ptr_eq` detects the mutation in O(1).
    dispatch_index: Arc<DispatchIndex>,
}
type PreIndexedHandlers = Arc<[(String, ExtensionHandler)]>;
struct DispatchIndex {
    indexed_extensions: Arc<Vec<LoadedExtension>>,
    static_handlers: Box<[PreIndexedHandlers]>,
    static_has_handlers_mask: u64,
    live_handler_cache: std::sync::Mutex<LiveHandlerCache>,
    loaded_extension_paths: Vec<String>,
}
struct LiveHandlerCache {
    generation: u64,
    has_handlers_mask: u64,
    live_kind_mask: u64,
    entries: [Option<PreIndexedHandlers>; EventKind::COUNT],
}
impl Default for LiveHandlerCache {
    fn default() -> Self {
        Self {
            generation: 0,
            has_handlers_mask: 0,
            live_kind_mask: 0,
            entries: std::array::from_fn(|_| None),
        }
    }
}
impl LiveHandlerCache {
    fn refresh_if_stale(
        &mut self,
        static_mask: u64,
        extensions: &[LoadedExtension],
        runtime: &ExtensionRuntime,
    ) {
        let current_gen = runtime.live_handlers_generation();
        if self.generation == current_gen {
            return;
        }
        let paths: Vec<&str> = extensions
            .iter()
            .map(|extension| extension.identity.path.as_str())
            .collect();
        let (live_mask, snapshot_gen) = runtime.live_handler_kind_mask(&paths);
        self.generation = snapshot_gen;
        self.live_kind_mask = live_mask;
        self.has_handlers_mask = static_mask | live_mask;
        for slot in &mut self.entries {
            *slot = None;
        }
    }
}
fn build_static_handlers(
    extensions: &[LoadedExtension],
    handle_ledgers: &crate::extension_handle_ledger::RunnerHandleLedgers,
) -> (Box<[PreIndexedHandlers]>, u64) {
    let mut mask = 0u64;
    let table: Vec<PreIndexedHandlers> = (0..EventKind::COUNT)
        .map(|index| {
            let kind = EventKind::ALL[index];
            let raw: Vec<(String, ExtensionHandler)> = if kind == EventKind::BeforeAgentStart {
                let mut ordinary = Vec::new();
                let mut third_party_last = Vec::new();
                let mut builtin_last = Vec::new();
                for e in extensions {
                    let loaded = e.handlers.get(&kind).map_or(&[][..], Vec::as_slice);
                    if loaded.is_empty() {
                        continue;
                    }
                    let loaded_opts = e.handler_options.get(&kind).map_or(&[][..], Vec::as_slice);
                    let is_builtin = e.identity.path.starts_with("<builtin:");
                    for (idx, handler) in loaded.iter().enumerate() {
                        let run_last = loaded_opts.get(idx).is_some_and(|opts| opts.run_last);
                        let target = if !run_last {
                            &mut ordinary
                        } else if is_builtin {
                            &mut builtin_last
                        } else {
                            &mut third_party_last
                        };
                        target.push((e.identity.path.clone(), handler.clone()));
                    }
                }
                ordinary.extend(third_party_last);
                ordinary.extend(builtin_last);
                ordinary
            } else {
                let mut out = Vec::new();
                for e in extensions {
                    if let Some(loaded) = e.handlers.get(&kind) {
                        for handler in loaded {
                            out.push((e.identity.path.clone(), handler.clone()));
                        }
                    }
                }
                out
            };
            if !raw.is_empty() {
                mask |= 1u64 << index;
            }
            let wrapped: Vec<(String, ExtensionHandler)> = raw
                .into_iter()
                .map(|(path, handler)| {
                    let handler = crate::extension_handle_ledger::owned_by(
                        handle_ledgers.ledger_for(&path),
                        handler,
                    );
                    (path.clone(), with_provider_exclude_path(path, handler))
                })
                .collect();
            Arc::from(wrapped)
        })
        .collect();
    (table.into_boxed_slice(), mask)
}
/// senpi `QUEUED_LIFECYCLE_EVENTS` plus the boundary events `emitBoundary` walks under the same budget.
const fn is_budgeted_event(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::AgentStart
            | EventKind::AgentEnd
            | EventKind::AgentSettled
            | EventKind::TurnStart
            | EventKind::MessageStart
            | EventKind::MessageUpdate
            | EventKind::MessageEnd
            | EventKind::ToolExecutionStart
            | EventKind::ToolExecutionUpdate
            | EventKind::ToolExecutionEnd
            | EventKind::TurnEnd
            | EventKind::AgentBeforeSettle
    )
}
#[derive(Default)]
struct LiveBindings {
    ui: Option<Arc<dyn ExtensionUi>>,
    mode: Option<(ExtensionMode, bool)>,
}
pub type RuntimeFactory =
    Arc<dyn Fn(ExtensionContext) -> ExtensionFuture<'static, ExtensionRunner> + Send + Sync>;
struct SharedExtension(Arc<dyn Extension>);
impl Extension for SharedExtension {
    fn register(&self, api: &mut ExtensionApi) {
        self.0.register(api);
    }
}
impl ExtensionRunner {
    /// Loaded extensions' live memory reporters, in extension load order.
    /// Report construction keeps the first registration of each name.
    pub fn get_memory_reporters(&self) -> Vec<NamedMemoryReporter> {
        self.extensions
            .iter()
            .flat_map(|extension| self.runtime.memory_reporters(&extension.identity.path))
            .collect()
    }
    pub fn new(
        extensions: Vec<LoadedExtension>,
        runtime: ExtensionRuntime,
        events: EventBus,
        context: ExtensionContext,
    ) -> Self {
        let handle_ledgers =
            crate::extension_handle_ledger::RunnerHandleLedgers::register_runner_extensions(
                &extensions,
            );
        let registrars = extensions
            .iter()
            .map(|extension| crate::mcp_server_registry::McpRegistrar {
                path: extension.identity.path.clone(),
                declarations: runtime
                    .live_mcp_servers(&extension.identity.path)
                    .unwrap_or_else(|| extension.mcp_servers.clone()),
            })
            .collect();
        runtime.mcp_registry().bind(registrars);
        let (static_handlers, static_has_handlers_mask) =
            build_static_handlers(&extensions, &handle_ledgers);
        let loaded_extension_paths = extensions
            .iter()
            .map(|e| e.identity.resolved_path.clone())
            .collect();
        let extensions = Arc::new(extensions);
        let dispatch_index = Arc::new(DispatchIndex {
            indexed_extensions: Arc::clone(&extensions),
            static_handlers,
            static_has_handlers_mask,
            live_handler_cache: std::sync::Mutex::new(LiveHandlerCache::default()),
            loaded_extension_paths,
        });
        let reload: ReloadState = Arc::new(std::sync::Mutex::new(None));
        let models_reload: ReloadState = Arc::new(std::sync::Mutex::new(None));
        let live_bindings: Arc<std::sync::Mutex<LiveBindings>> = Arc::default();
        let shared_error_sinks = Arc::new(std::sync::Mutex::new((Vec::new(), None)));
        let shared_base_context = Arc::new(std::sync::Mutex::new(context.clone()));
        let shared_context_actions: Arc<
            std::sync::Mutex<Option<Arc<dyn ExtensionContextActions>>>,
        > = Arc::new(std::sync::Mutex::new(None));
        let login_hook = build_provider_login_start_hook(
            Arc::clone(&extensions),
            events.clone(),
            Arc::clone(&live_bindings),
            Arc::clone(&shared_base_context),
            Arc::clone(&shared_context_actions),
            Arc::clone(&reload),
            Arc::clone(&models_reload),
            handle_ledgers.clone(),
            Arc::clone(&shared_error_sinks),
        );
        runtime.set_provider_login_start(Some(Arc::downgrade(&login_hook)));
        Self {
            handle_ledgers,
            session_start_turns: Arc::new(
                crate::session_start_turn_gate::SessionStartTurnGate::new(Arc::new(|_| {})),
            ),
            reported_child_module_replacements: Arc::default(),
            extensions,
            runtime,
            events,
            factory_context: context.clone(),
            context,
            error_listeners: Vec::new(),
            errors: Vec::new(),
            warnings: Vec::new(),
            shutdown_warn_ms: 2000,
            shutdown_timeout_ms: 10000,
            hook_observer: None,
            lifecycle_attention: Arc::default(),
            lifecycle_human_wait: Arc::default(),
            warning_listener: None,
            next_hook_index: 0,
            context_actions: None,
            reload,
            models_reload,
            shutdown_budget: None,
            shutdown_quit_budget: None,
            process_exit_requested_at: Arc::new(std::sync::Mutex::new(None)),
            runtime_factory: None,
            context_session_manager: Arc::new(std::sync::Mutex::new(None)),
            live_bindings,
            session_error_listener: None,
            event_handler_budget: None,
            handler_stall_listener: None,
            handler_turn_scope: None,
            reported_invalid_handler_budget: Arc::default(),
            held_handler_waits: Arc::default(),
            shared_error_sinks,
            shared_base_context,
            shared_context_actions,
            login_start_guard: Arc::new(std::sync::Mutex::new(Some(login_hook))),
            mcp_change_guard: Arc::new(std::sync::Mutex::new(None)),
            dispatch_index,
        }
    }
    pub fn from_static(extensions: Vec<Box<dyn Extension>>, context: ExtensionContext) -> Self {
        Self::from_shared_static(extensions.into_iter().map(Arc::from).collect(), context)
    }
    fn from_shared_static(extensions: Vec<Arc<dyn Extension>>, context: ExtensionContext) -> Self {
        let retained = extensions.clone();
        let factories = extensions
            .into_iter()
            .enumerate()
            .map(|(index, extension)| {
                let path = format!("<inline:{}>", index.saturating_add(1));
                let source_info = SourceInfo {
                    path: path.clone(),
                    source: "inline".into(),
                    ..SourceInfo::default()
                };
                crate::loader::NativeExtensionFactory {
                    path,
                    source_info,
                    extension: Box::new(SharedExtension(extension)),
                }
            })
            .collect();
        let loaded = crate::loader::load_extensions(
            factories,
            &context.cwd,
            ExtensionSessionProfile::default(),
        );
        let mut runner = Self::new(loaded.extensions, loaded.runtime, loaded.events, context);
        runner.runtime_factory = Some(Arc::new(move |context| {
            let extensions = retained.clone();
            Box::pin(async move { Ok(Self::from_shared_static(extensions, context)) })
        }));
        for error in loaded.errors {
            runner.emit_error(error);
        }
        runner
    }
    pub fn set_runtime_factory(&mut self, factory: RuntimeFactory) {
        self.runtime_factory = Some(factory);
    }
    pub fn bind_native_factory_loader(
        &mut self,
        loader: Arc<dyn Fn() -> Vec<crate::loader::NativeExtensionFactory> + Send + Sync>,
        profile: ExtensionSessionProfile,
    ) {
        self.set_runtime_factory(Arc::new(move |context| {
            let loaded = crate::loader::load_extensions(loader(), &context.cwd, profile.clone());
            let loader = loader.clone();
            let profile = profile.clone();
            Box::pin(async move {
                let mut runner =
                    Self::new(loaded.extensions, loaded.runtime, loaded.events, context);
                runner.bind_native_factory_loader(loader, profile);
                for error in loaded.errors {
                    runner.emit_error(error);
                }
                Ok(runner)
            })
        }));
    }
    pub fn from_async_factories(
        factories: Vec<crate::loader::NativeAsyncExtensionFactory>,
        context: ExtensionContext,
        profile: ExtensionSessionProfile,
    ) -> ExtensionFuture<'static, Self> {
        Box::pin(async move {
            let retained = factories.clone();
            let loaded =
                crate::loader::load_extensions_async(factories, &context.cwd, profile.clone())
                    .await;
            let mut runner = Self::new(loaded.extensions, loaded.runtime, loaded.events, context);
            runner.set_runtime_factory(Arc::new(move |context| {
                Self::from_async_factories(retained.clone(), context, profile.clone())
            }));
            for error in loaded.errors {
                runner.emit_error(error);
            }
            Ok(runner)
        })
    }
    pub fn from_loaded_extensions(
        loaded: crate::loader::LoadExtensionsResult,
        factories: Vec<crate::loader::NativeAsyncExtensionFactory>,
        context: ExtensionContext,
        profile: ExtensionSessionProfile,
    ) -> Self {
        let mut runner = Self::new(loaded.extensions, loaded.runtime, loaded.events, context);
        runner.set_runtime_factory(Arc::new(move |context| {
            Self::from_async_factories(factories.clone(), context, profile.clone())
        }));
        for error in loaded.errors {
            runner.emit_error(error);
        }
        runner
    }
    pub async fn recreate(&self) -> Result<Self, ExtensionFailure> {
        self.recreate_with_context(self.factory_context.clone())
            .await
    }
    pub async fn recreate_with_context(
        &self,
        context: ExtensionContext,
    ) -> Result<Self, ExtensionFailure> {
        let factory = self
            .runtime_factory
            .as_ref()
            .ok_or_else(|| ExtensionFailure::new("Extension runtime factory is not bound"))?;
        let mut runner = factory(context).await?;
        // Launch flag values (`--mcp-config`, `--permission-preset`, ...) belong to the process, not
        // to one runtime: every renewal (new session, fork, resume, reload) starts with them.
        for (name, value) in self.runtime.flag_values() {
            runner.runtime.set_flag(&name, value);
        }
        runner.runtime_factory = self.runtime_factory.clone();
        runner.error_listeners = self.error_listeners.clone();
        runner.session_error_listener = self.session_error_listener.clone();
        *runner
            .shared_error_sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (
            runner.error_listeners.clone(),
            runner.session_error_listener.clone(),
        );
        runner.warning_listener = self.warning_listener.clone();
        runner.hook_observer = self.hook_observer.clone();
        runner.shutdown_budget = self.shutdown_budget.clone();
        runner.shutdown_quit_budget = self.shutdown_quit_budget.clone();
        runner.shutdown_warn_ms = self.shutdown_warn_ms;
        runner.shutdown_timeout_ms = self.shutdown_timeout_ms;
        runner.event_handler_budget = self.event_handler_budget.clone();
        runner.handler_stall_listener = self.handler_stall_listener.clone();
        runner.handler_turn_scope = self.handler_turn_scope.clone();
        Ok(runner)
    }
    pub fn ensure_recreation_available(&self) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        self.runtime_factory
            .as_ref()
            .ok_or_else(|| ExtensionFailure::new("Extension runtime factory is not bound"))?;
        Ok(())
    }
    pub fn bind_core(&mut self, actions: Arc<dyn ExtensionActions>, context: ExtensionContext) {
        self.runtime.bind(Arc::new(GatedActions {
            inner: actions,
            gate: Arc::clone(&self.session_start_turns),
        }));
        *self
            .shared_base_context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = context.clone();
        self.context = context;
        *self
            .context_session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let mcp_hook = build_mcp_change_hook(
            Arc::clone(&self.extensions),
            Arc::clone(&self.live_bindings),
            Arc::clone(&self.shared_base_context),
            Arc::clone(&self.shared_context_actions),
            Arc::clone(&self.reload),
            Arc::clone(&self.models_reload),
            self.handle_ledgers.clone(),
            Arc::clone(&self.shared_error_sinks),
        );
        self.runtime
            .mcp_registry()
            .set_change_listener(Some(Arc::downgrade(&mcp_hook)));
        *self
            .mcp_change_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(mcp_hook);
    }
    pub fn bind_context_actions(
        &mut self,
        actions: Arc<dyn ExtensionContextActions>,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        let prompt_actions = Arc::clone(&actions);
        self.context.get_system_prompt_fn = Arc::new(move || prompt_actions.get_system_prompt());
        let option_actions = Arc::clone(&actions);
        self.context.get_system_prompt_options_fn =
            Arc::new(move || option_actions.get_system_prompt_options());
        self.context_actions = Some(Arc::clone(&actions));
        *self
            .shared_context_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&actions));
        self.context.session_manager = Arc::new(ContextSessionManager {
            session: Arc::clone(&self.context.session_manager),
            actions,
            runtime: self.runtime.clone(),
            reload: Arc::clone(&self.reload),
            models_reload: Arc::clone(&self.models_reload),
            provider_runner: None,
            errors: self.error_sink(),
        });
        *self
            .context_session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }
    pub fn bind_providers(
        &mut self,
        actions: Arc<dyn ExtensionProviderActions>,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.bind_providers(actions)?;
        for error in self.runtime.take_provider_errors() {
            self.emit_error(error);
        }
        Ok(())
    }
    pub fn bind_ui(&mut self, ui: Arc<dyn ExtensionUi>) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        let wait = Arc::clone(&self.lifecycle_human_wait);
        let attention = Arc::clone(&self.lifecycle_attention);
        let ui: Arc<dyn ExtensionUi> = Arc::new(crate::ui::LifecycleUi::new(
            ui,
            self.runtime.clone(),
            Arc::new(move |event| {
                match event {
                    ExtensionEvent::UiPromptStart { kind, .. } => {
                        *wait
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(
                            serde_json::json!({"kind": if matches!(kind, UiPromptKind::Confirm) { "approval" } else { "question" }, "requestId": uuid::Uuid::new_v4().to_string(), "revision": 1, "since": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)}),
                        );
                    }
                    ExtensionEvent::UiPromptEnd { .. } => {
                        wait.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take();
                    }
                    _ => return,
                }
                let observer = attention
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(observer) = observer {
                    observer();
                }
            }),
        ));
        self.context.ui = Arc::clone(&ui);
        self.live_bindings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ui = Some(ui);
        *self
            .context_session_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }
    pub fn set_extension_mode(
        &mut self,
        mode: ExtensionMode,
        has_ui: bool,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        self.context.mode = mode;
        self.context.has_ui = has_ui;
        self.live_bindings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mode = Some((mode, has_ui));
        Ok(())
    }
    pub fn bind_session_actions(
        &self,
        actions: Arc<dyn ExtensionSessionActions>,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        for extension in self.extensions.iter() {
            for activator in &extension.lazy_tool_activators {
                actions.register_lazy_tool_activator(Arc::clone(activator))?;
            }
            for source in &extension.native_tool_search_injection_failure_sources {
                actions.register_native_tool_search_injection_failure_source(Arc::clone(source))?;
            }
            for (name, hint) in &extension.removed_tool_hints {
                actions.register_removed_tool_hint(name, hint)?;
            }
        }
        self.runtime.bind_session_actions(actions);
        Ok(())
    }
    pub fn create_command_context(
        &self,
        actions: Arc<dyn ExtensionCommandContextActions>,
    ) -> Result<ExtensionCommandContext, ExtensionFailure> {
        Ok(ExtensionCommandContext {
            context: self.create_context()?,
            actions: Arc::new(CommandActions {
                inner: actions,
                reload: self.reload.clone(),
                models_reload: self.models_reload.clone(),
                runtime: self.runtime.clone(),
                replaced: Arc::default(),
            }),
            runtime: self.runtime.clone(),
        })
    }
    pub async fn prepare_provider_request(
        &self,
        messages: Vec<AgentMessage>,
        exclude_path: Option<String>,
    ) -> Result<ProviderRequestPreparation, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut context_runner = self.clone();
        let messages = context_runner
            .emit_context_owned_from(
                messages,
                ContextEntryIds::default(),
                exclude_path.as_deref(),
                ContextEventSource::Projection,
            )
            .await
            .map_err(|failure| failure.error)?;
        let payload_runner = self.clone();
        let header_runner = self.clone();
        Ok(ProviderRequestPreparation {
            messages,
            transform_payload: Arc::new(move |payload| {
                let mut runner = payload_runner.clone();
                let exclude = exclude_path.clone();
                Box::pin(async move {
                    runner.runtime.assert_active()?;
                    runner
                        .emit_before_provider_request(payload, exclude.as_deref())
                        .await
                })
            }),
            transform_headers: Arc::new(move |headers| {
                let mut runner = header_runner.clone();
                Box::pin(async move {
                    runner.runtime.assert_active()?;
                    runner.emit_before_provider_headers(headers).await
                })
            }),
        })
    }
    pub async fn invoke_command(
        &self,
        name: &str,
        args: &str,
        context: &ExtensionCommandContext,
    ) -> Result<(), ExtensionFailure> {
        self.runtime.assert_active()?;
        let commands = self.get_registered_commands();
        let resolved = commands
            .iter()
            .find(|command| command.invocation_name == name)
            .ok_or_else(|| ExtensionFailure::new(format!("Unknown extension command: {name}")))?;
        let handlers = self
            .extensions
            .iter()
            .find_map(|extension| {
                let (commands, handlers) = self.live_command_snapshot(extension);
                commands
                    .iter()
                    .any(|command| Arc::ptr_eq(&command.handler, &resolved.command.handler))
                    .then_some(handlers)
            })
            .ok_or_else(|| ExtensionFailure::new("Command owner is unavailable"))?;
        // A command may retire its own runtime through session navigation. Track that per
        // invocation so an unrelated invalidation still rejects a pending command's completion.
        let replaced = Arc::default();
        let context = ExtensionCommandContext {
            actions: Arc::new(CommandActions {
                inner: context.actions.clone(),
                reload: Arc::default(),
                models_reload: Arc::default(),
                runtime: self.runtime.clone(),
                replaced: Arc::clone(&replaced),
            }),
            ..context.clone()
        };
        match handlers.get(&resolved.command.name) {
            Some(handler) => handler(args, &context).await,
            None => (resolved.command.handler)(args, &context.context).await,
        }?;
        if replaced.load(std::sync::atomic::Ordering::SeqCst) {
            Ok(())
        } else {
            self.runtime.assert_active()
        }
    }
    pub async fn apply_fast_mode(
        &self,
        enabled: bool,
        context: &ExtensionContext,
    ) -> Result<FastModeResult, ExtensionFailure> {
        self.runtime.assert_active()?;
        let extension = self
            .extensions
            .iter()
            .find(|extension| extension.identity.path == "<builtin:service-tier>")
            .ok_or_else(|| ExtensionFailure::new("Fast mode extension is not registered"))?;
        let action = extension
            .fast_mode_action
            .as_ref()
            .ok_or_else(|| ExtensionFailure::new("Fast mode action is not registered"))?;
        let result = action(enabled, context.clone()).await?;
        self.runtime.assert_active()?;
        Ok(result)
    }
    pub fn get_shortcuts(&self) -> BTreeMap<String, ExtensionShortcut> {
        let mut shortcuts = BTreeMap::new();
        for extension in self.extensions.iter() {
            for (key, shortcut) in self
                .runtime
                .live_shortcuts(&extension.identity.path)
                .unwrap_or_else(|| extension.shortcuts.clone())
            {
                shortcuts.insert(key.to_lowercase(), shortcut);
            }
        }
        shortcuts
    }
    pub fn resolve_shortcuts(
        &self,
        builtins: &BTreeMap<String, BuiltinShortcut>,
    ) -> (BTreeMap<String, ExtensionShortcut>, Vec<ShortcutDiagnostic>) {
        let mut shortcuts: BTreeMap<String, ExtensionShortcut> = BTreeMap::new();
        let mut diagnostics = Vec::new();
        for extension in self.extensions.iter() {
            for (key, shortcut) in self
                .runtime
                .live_shortcuts(&extension.identity.path)
                .unwrap_or_else(|| extension.shortcuts.clone())
            {
                let normalized = key.to_lowercase();
                if let Some(builtin) = builtins.get(&normalized) {
                    if builtin.restrict_override {
                        diagnostics.push(ShortcutDiagnostic { message: format!("Extension shortcut '{key}' from {} conflicts with built-in shortcut. Skipping.", shortcut.extension_path), path: shortcut.extension_path.clone() });
                        continue;
                    }
                    diagnostics.push(ShortcutDiagnostic { message: format!("Extension shortcut conflict: '{key}' is built-in shortcut for {} and {}. Using {}.", builtin.keybinding, shortcut.extension_path, shortcut.extension_path), path: shortcut.extension_path.clone() });
                }
                if let Some(existing) = shortcuts.get(&normalized) {
                    diagnostics.push(ShortcutDiagnostic { message: format!("Extension shortcut conflict: '{key}' registered by both {} and {}. Using {}.", existing.extension_path, shortcut.extension_path, shortcut.extension_path), path: shortcut.extension_path.clone() });
                }
                shortcuts.insert(normalized, shortcut.clone());
            }
        }
        (shortcuts, diagnostics)
    }
    pub fn transform_markdown(&self, markdown: &str, context: &MarkdownTransformContext) -> String {
        let mut transformed = markdown.to_owned();
        for extension in self.extensions.iter() {
            if let Some(transformer) = self
                .runtime
                .live_markdown_transformer(&extension.identity.path)
                .or_else(|| extension.markdown_transformer.clone())
            {
                transformed = transformer(&transformed, context);
            }
        }
        transformed
    }
    pub async fn handle_rpc_request(
        &self,
        name: &str,
        data: JsonValue,
    ) -> Result<JsonValue, ExtensionFailure> {
        self.runtime.assert_active()?;
        let name = name.trim();
        if name.is_empty() {
            return Err(ExtensionFailure::new(
                "Extension RPC request name must not be empty",
            ));
        }
        let mut handlers = self
            .extensions
            .iter()
            .filter_map(|extension| self.extension_rpc_handler(extension, name));
        let handler = handlers.next().ok_or_else(|| {
            ExtensionFailure::new(format!("Unknown extension RPC request: {name}"))
        })?;
        if handlers.next().is_some() {
            return Err(ExtensionFailure::new(format!(
                "Multiple extension RPC request handlers registered: {name}"
            )));
        }
        let result = handler(data).await?;
        self.runtime.assert_active()?;
        Ok(result)
    }
    /// Whether a loaded extension serves the RPC request `name` (what `handle_rpc_request` would
    /// dispatch to), so a host can answer an advertised but unserved request with a typed code.
    pub fn has_rpc_handler(&self, name: &str) -> bool {
        let name = name.trim();
        self.extensions
            .iter()
            .any(|extension| self.extension_rpc_handler(extension, name).is_some())
    }
    /// One extension's handler for `name`: its live entry first, then its load-time registration.
    /// Per-name so a later same-path registration (e.g. the deferred task component under
    /// `<builtin:omo>`) cannot hide handlers registered at load; one extension counts once.
    fn extension_rpc_handler(
        &self,
        extension: &LoadedExtension,
        name: &str,
    ) -> Option<ExtensionRpcRequestHandler> {
        self.runtime
            .live_rpc_handlers(&extension.identity.path)
            .and_then(|live| live.get(name).cloned())
            .or_else(|| extension.rpc_handlers.get(name).cloned())
    }
    pub fn create_context(&self) -> Result<ExtensionContext, ExtensionFailure> {
        self.create_context_for_extension(None)
    }
    /// `_exclude_path` is retained for call-site parity; the provider-exclusion path now travels in
    /// the `PROVIDER_EXCLUDE_PATH` task-local (set by `with_provider_exclude_path`), so the returned
    /// `ctx.session_manager` can be ONE stable adapter per runner (upstream `runner.sessionManager`).
    pub fn create_context_for_extension(
        &self,
        _exclude_path: Option<&str>,
    ) -> Result<ExtensionContext, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut context = self.context.clone();
        {
            let live = self
                .live_bindings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(ui) = &live.ui {
                context.ui = Arc::clone(ui);
            }
            if let Some((mode, has_ui)) = live.mode {
                context.mode = mode;
                context.has_ui = has_ui;
            }
        }
        if let Some(actions) = &self.context_actions {
            // ONE stable adapter per runner (session/generation) so identity matches upstream's
            // single `runner.sessionManager`. A single locked `get_or_insert_with` keeps concurrent
            // dispatches from allocating distinct adapters; the closure only reads `self` (Arc clone,
            // never re-locks the cache), so it cannot recursively lock.
            let adapter = self
                .context_session_manager
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert_with(|| {
                    // The adapter reaches the runner to re-run the nested provider dispatch, but that
                    // clone must NOT reach this cache through `context_session_manager` or the pair forms
                    // a strong cycle (`cache -> adapter -> runner -> cache`) that keeps the runner and its
                    // runtime alive forever. Detach the clone's cache so the edge never closes; the
                    // adapter still owns the clone, preserving its lifetime.
                    let mut provider_runner = self.clone();
                    provider_runner.context_session_manager = Arc::new(std::sync::Mutex::new(None));
                    Arc::new(ContextSessionManager {
                        session: Arc::clone(&self.context.session_manager),
                        actions: Arc::clone(actions),
                        runtime: self.runtime.clone(),
                        reload: Arc::clone(&self.reload),
                        models_reload: Arc::clone(&self.models_reload),
                        provider_runner: Some(provider_runner),
                        errors: self.error_sink(),
                    }) as Arc<dyn SessionManager>
                })
                .clone();
            context.session_manager = adapter;
            // Fresh per-invocation signal, matching upstream `createContext`'s closure variable.
            context.compaction_signal = Arc::new(std::sync::Mutex::new(None));
        }
        if let Some(actions) = context.session_manager.extension_context_actions() {
            actions.assert_active()?;
            context.model = actions.get_model();
            context.service_tier = actions.get_service_tier();
            context.effective_service_tier = actions.get_effective_service_tier();
            context.scoped_models = actions.get_scoped_models();
            context.agent_dir = actions.get_agent_dir();
            context.signal = actions.get_signal();
            context.steering_signal = actions.get_steering_signal();
            context.thinking_level = actions.get_thinking_level();
        }
        // PERF-DIVERGENCE(senpi runner.ts): upstream rebuilds `loadedExtensionPaths` per
        // `createContext` call; this port clones the precomputed `Vec<String>` cached at init
        // when `self.extensions` has not been mutated after `ExtensionRunner::new`.
        context.loaded_extension_paths =
            if Arc::ptr_eq(&self.extensions, &self.dispatch_index.indexed_extensions) {
                self.dispatch_index.loaded_extension_paths.clone()
            } else {
                self.extensions
                    .iter()
                    .map(|e| e.identity.resolved_path.clone())
                    .collect()
            };
        context.registered_mcp_servers = self.get_registered_mcp_servers();
        Ok(context)
    }
    pub fn invalidate(&self, message: &str) {
        self.runtime.invalidate(message);
        self.events.clear();
        *self
            .login_start_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .mcp_change_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
    pub async fn emit_removed_extensions(
        &mut self,
        reason: SessionReason,
        removed: Vec<ExtensionIdentity>,
    ) {
        let mut event = ExtensionEvent::SessionExtensionsRemoved { reason, removed };
        for (path, handler) in self.handlers(EventKind::SessionExtensionsRemoved).iter() {
            if let Err(error) = handler(&mut event, &self.context).await {
                self.report(path, EventKind::SessionExtensionsRemoved, error);
            }
        }
    }
    pub fn on_error(&mut self, listener: ErrorListener) {
        self.error_listeners.push(listener.clone());
        self.shared_error_sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
            .push(listener);
    }
    /// Replace the single session-bound error listener (pinned unsubscribe-then-`onError`).
    pub fn set_session_error_listener(&mut self, listener: Option<ErrorListener>) {
        self.session_error_listener = listener.clone();
        self.shared_error_sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1 = listener;
    }
    pub fn has_session_error_listener(&self) -> bool {
        self.session_error_listener.is_some()
    }
    pub fn set_tool_hook_lifecycle_observer(&mut self, observer: Option<HookObserver>) {
        self.hook_observer = observer;
    }
    pub fn set_warning_listener(&mut self, listener: Option<WarningListener>) {
        self.warning_listener = listener;
    }
    pub fn set_shutdown_budget_resolver(
        &mut self,
        resolver: Arc<dyn Fn() -> (u64, u64) + Send + Sync>,
    ) {
        self.shutdown_budget = Some(resolver);
    }
    /// senpi `setEventHandlerBudget`: the host's budget for handlers of the queued lifecycle and boundary
    /// events, who hears their stalls, and the turn that owns a wait started now (the turn deadline
    /// releases only its own turn's waits).
    pub fn set_event_handler_budget(
        &mut self,
        budget: handler_budget::HandlerBudgetResolver,
        on_stall: handler_budget::HandlerStallListener,
        turn_scope: Option<handler_budget::HandlerTurnScope>,
    ) {
        self.event_handler_budget = Some(budget);
        self.handler_stall_listener = Some(on_stall);
        self.handler_turn_scope = turn_scope;
    }
    /// senpi `releaseHeldHandlers`: stops waiting on the given turn's handlers that are still running.
    pub fn release_held_handlers(&self, turn: u64) -> usize {
        self.held_handler_waits.release(turn)
    }
    /// Resolved once per emission, before any handler starts. An invalid setting is reported once and the
    /// shipped defaults apply.
    fn resolve_event_handler_budget(&self) -> handler_budget::ExtensionHandlerBudget {
        let Some(resolve) = &self.event_handler_budget else {
            return handler_budget::ExtensionHandlerBudget::UNBOUNDED;
        };
        match resolve() {
            Ok(budget) => budget,
            Err(message) => {
                if !self
                    .reported_invalid_handler_budget
                    .swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    diagnostic(&format!(
                        "Using the default extension event handler budget (warn {}ms, hard cap {}ms): {message}",
                        handler_budget::DEFAULT_EXTENSION_EVENT_HANDLER_WARN_MS,
                        handler_budget::DEFAULT_EXTENSION_EVENT_HANDLER_TIMEOUT_MS,
                    ));
                }
                handler_budget::ExtensionHandlerBudget::DEFAULT
            }
        }
    }
    /// The budget, held-wait registry and turn scope for one emission of `kind`, or `None` when the event
    /// is not host-budgeted.
    fn handler_budget_for(
        &self,
        kind: EventKind,
    ) -> Option<(
        handler_budget::ExtensionHandlerBudget,
        Arc<handler_budget::HeldHandlerWaits>,
        u64,
    )> {
        if !is_budgeted_event(kind) || !self.has_handlers(kind) {
            return None;
        }
        Some((
            self.resolve_event_handler_budget(),
            Arc::clone(&self.held_handler_waits),
            self.handler_turn_scope.as_ref().map_or(0, |scope| scope()),
        ))
    }
    fn report_stopped_handler(
        &mut self,
        path: &str,
        kind: EventKind,
        verdict: handler_budget::HandlerStopVerdict,
        budget: handler_budget::ExtensionHandlerBudget,
    ) {
        self.emit_error(ExtensionError {
            extension_path: path.into(),
            event: kind.as_str().into(),
            error: handler_budget::stopped_handler_error(verdict, budget),
            stack: None,
        });
    }
    pub fn set_shutdown_quit_budget_resolver(
        &mut self,
        resolver: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) {
        self.shutdown_quit_budget = Some(resolver);
    }
    /// The next `quit` emission ends in process exit, so its handlers share the total quit budget (senpi#3711).
    /// A quit that keeps the process alive (closing one session on an RPC host) keeps only the per-handler limits.
    pub fn arm_process_exit_budget(&self) {
        if let Ok(mut requested) = self.process_exit_requested_at.lock() {
            requested.get_or_insert_with(std::time::Instant::now);
        }
    }
    /// senpi `emitSessionShutdownEvent`: arms the process-exit quit budget only for a `quit` that exits
    /// the process, then emits when any handler is registered. Returns whether handlers were emitted to.
    pub async fn emit_session_shutdown_event(
        &mut self,
        event: SessionShutdownEvent,
        process_exit: bool,
    ) -> Result<bool, ExtensionFailure> {
        if process_exit && event.reason == SessionReason::Quit {
            self.arm_process_exit_budget();
        }
        let emitted = self.has_handlers(EventKind::SessionShutdown);
        let outcome = if emitted {
            self.emit(ExtensionEvent::SessionShutdown(event))
                .await
                .map(|_| ())
        } else {
            Ok(())
        };
        self.reclaim_handles();
        outcome.map(|()| emitted)
    }
    /// The bound error listeners as one sink, for errors raised after the dispatch returned.
    fn error_sink(&self) -> ErrorListener {
        let listeners = self.error_listeners.clone();
        let session = self.session_error_listener.clone();
        Arc::new(move |error: &ExtensionError| {
            for listener in listeners.iter().chain(&session) {
                listener(error);
            }
        })
    }
    pub fn emit_error(&mut self, error: ExtensionError) {
        for listener in &self.error_listeners {
            listener(&error);
        }
        if let Some(listener) = &self.session_error_listener {
            listener(&error);
        }
        self.errors.push(error);
    }
    fn report(&mut self, path: &str, kind: EventKind, error: ExtensionFailure) {
        self.emit_error(ExtensionError {
            extension_path: path.into(),
            event: kind.as_str().into(),
            error: error.message,
            stack: error.stack,
        });
    }
    pub fn has_handlers(&self, kind: EventKind) -> bool {
        // PERF-DIVERGENCE(senpi runner.ts): upstream scans all extensions on every call; this port
        // checks a precomputed 64-bit mask in O(1) when no live handlers exist and caches the
        // merged live bitmask by `live_handlers_generation` when dynamic handlers are registered.
        if !Arc::ptr_eq(&self.extensions, &self.dispatch_index.indexed_extensions) {
            return self.extensions.iter().any(|e| {
                e.handlers.get(&kind).is_some_and(|h| !h.is_empty())
                    || self.runtime.has_live_handlers(&e.identity.path, kind)
            });
        }
        let bit = 1u64 << kind.index();
        let generation = self.runtime.live_handlers_generation();
        let static_mask = self.dispatch_index.static_has_handlers_mask;
        if generation == 0 || (static_mask & bit) != 0 {
            return (static_mask & bit) != 0;
        }
        let mut cache = self
            .dispatch_index
            .live_handler_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.refresh_if_stale(static_mask, &self.extensions, &self.runtime);
        (cache.has_handlers_mask & bit) != 0
    }
    /// Whether a loaded extension handles `mcp_servers_change`, making it the owner that connects
    /// registered MCP servers (`senpi#4604`).
    pub fn extension_connects_mcp_servers(&self) -> bool {
        self.has_handlers(EventKind::McpServersChange)
    }
    /// Whether this runner serves a remote hand whose agent loop runs elsewhere (S29 stub).
    pub fn is_loop_remote(&self) -> bool {
        false
    }
    pub fn set_lifecycle_attention_observer(&self, observer: Arc<dyn Fn() + Send + Sync>) {
        *self
            .lifecycle_attention
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(observer);
    }
    pub fn get_lifecycle_human_wait(&self) -> Option<JsonValue> {
        if self.context.mode == ExtensionMode::Rpc {
            return None;
        }
        self.lifecycle_human_wait
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn get_third_party_session_start_paths(&self) -> Vec<String> {
        self.extensions
            .iter()
            .filter(|ext| {
                ext.source_info.source != "builtin"
                    && ext
                        .handlers
                        .get(&EventKind::SessionStart)
                        .is_some_and(|handlers| !handlers.is_empty())
            })
            .map(|ext| ext.identity.path.clone())
            .collect()
    }

    pub fn extension_paths(&self) -> Vec<String> {
        self.extensions
            .iter()
            .map(|extension| extension.identity.path.clone())
            .collect()
    }
    pub fn third_party_session_start_paths(&self) -> Vec<String> {
        self.get_third_party_session_start_paths()
    }

    pub fn preview_unsafe_before_agent_start_paths(&self) -> Vec<String> {
        self.extensions
            .iter()
            .filter_map(|extension| {
                let handlers = extension.handlers.get(&EventKind::BeforeAgentStart)?;
                let options = extension.handler_options.get(&EventKind::BeforeAgentStart);
                handlers
                    .iter()
                    .enumerate()
                    .any(|(index, _)| {
                        !options
                            .and_then(|options| options.get(index))
                            .is_some_and(|options| options.preview_safe)
                    })
                    .then(|| extension.identity.path.clone())
            })
            .collect()
    }
    fn handlers(&self, kind: EventKind) -> PreIndexedHandlers {
        // PERF-DIVERGENCE(senpi runner.ts): returns a pre-indexed `Arc` slice of already-wrapped
        // handlers in O(1) when `live_handlers_generation == 0`, and caches merged live+static
        // wrapped slices per generation when dynamic handlers are present.
        if !Arc::ptr_eq(&self.extensions, &self.dispatch_index.indexed_extensions) {
            return Arc::from(
                self.raw_handlers(kind)
                    .into_iter()
                    .map(|(path, handler)| {
                        let handler = crate::extension_handle_ledger::owned_by(
                            self.handle_ledgers.ledger_for(&path),
                            handler,
                        );
                        (path.clone(), with_provider_exclude_path(path, handler))
                    })
                    .collect::<Vec<_>>(),
            );
        }
        let index = kind.index();
        let generation = self.runtime.live_handlers_generation();
        if generation == 0 {
            return Arc::clone(&self.dispatch_index.static_handlers[index]);
        }
        let mut cache = self
            .dispatch_index
            .live_handler_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.refresh_if_stale(
            self.dispatch_index.static_has_handlers_mask,
            &self.extensions,
            &self.runtime,
        );
        if let Some(cached) = &cache.entries[index] {
            return Arc::clone(cached);
        }
        let bit = 1u64 << index;
        let built: PreIndexedHandlers = if (cache.live_kind_mask & bit) == 0 {
            Arc::clone(&self.dispatch_index.static_handlers[index])
        } else {
            Arc::from(
                self.raw_handlers(kind)
                    .into_iter()
                    .map(|(path, handler)| {
                        let handler = crate::extension_handle_ledger::owned_by(
                            self.handle_ledgers.ledger_for(&path),
                            handler,
                        );
                        (path.clone(), with_provider_exclude_path(path, handler))
                    })
                    .collect::<Vec<_>>(),
            )
        };
        cache.entries[index] = Some(Arc::clone(&built));
        built
    }
    /// True while `session_start` handlers run and the turns they trigger are still held.
    pub fn session_start_turns_held(&self) -> bool {
        self.session_start_turns.holding()
    }
    /// The gate that holds extension-requested turns while `session_start` handlers dispatch.
    pub fn session_start_turns(&self) -> Arc<crate::session_start_turn_gate::SessionStartTurnGate> {
        Arc::clone(&self.session_start_turns)
    }
    /// Every registered child module by id. The last extension to register an id wins, in load
    /// order; each replacement is logged once.
    pub fn get_all_child_modules(&self) -> BTreeMap<String, RegisteredChildModule> {
        let mut reported = self
            .reported_child_module_replacements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (modules, warnings) = merge_child_modules(
            self.extensions
                .iter()
                .map(|extension| (extension.identity.path.as_str(), &extension.child_modules)),
            &mut reported,
        );
        drop(reported);
        for warning in warnings {
            diagnostic(&warning);
        }
        modules
    }
    /// Emits `held_wakes_released`: sources released by real input or an explicit Resume.
    pub async fn emit_held_wakes_released(
        &mut self,
        sources: BTreeMap<String, u32>,
    ) -> Result<(), ExtensionFailure> {
        self.emit(ExtensionEvent::HeldWakesReleased { sources })
            .await
            .map(|_| ())
    }
    /// `reclaimRunnerHandles`: closes leaked handles and reports one warning per extension.
    pub fn reclaim_handles(&mut self) {
        for message in self.handle_ledgers.reclaim_all() {
            if let Some(listener) = &self.warning_listener {
                listener(&message);
            }
            self.warnings.push(message);
        }
    }
    fn raw_handlers(&self, kind: EventKind) -> Vec<(String, ExtensionHandler)> {
        if kind != EventKind::BeforeAgentStart {
            return raw_handlers_for_extensions(&self.extensions, &self.runtime, kind);
        }
        // `beforeAgentStartDispatchOrder` (senpi runner.ts): ordinary handlers, then third-party
        // `runLast` handlers, then builtin `runLast` handlers.
        let mut ordinary = Vec::new();
        let mut third_party_last = Vec::new();
        let mut builtin_last = Vec::new();
        for e in self.extensions.iter() {
            let loaded = e.handlers.get(&kind).map_or(&[][..], Vec::as_slice);
            let loaded_opts = e.handler_options.get(&kind).map_or(&[][..], Vec::as_slice);
            let (live, live_opts) = self
                .runtime
                .live_handlers_with_options(&e.identity.path, kind)
                .unwrap_or_default();
            if loaded.is_empty() && live.is_empty() {
                continue;
            }
            let is_builtin = e.identity.path.starts_with("<builtin:");
            let mut seen_ptrs = Vec::new();
            for (index, handler) in loaded.iter().enumerate() {
                seen_ptrs.push(Arc::as_ptr(handler) as *const ());
                let run_last = loaded_opts.get(index).is_some_and(|opts| opts.run_last);
                let target = if !run_last {
                    &mut ordinary
                } else if is_builtin {
                    &mut builtin_last
                } else {
                    &mut third_party_last
                };
                target.push((e.identity.path.clone(), handler.clone()));
            }
            for (index, handler) in live.into_iter().enumerate() {
                let ptr = Arc::as_ptr(&handler) as *const ();
                if seen_ptrs.contains(&ptr) {
                    continue;
                }
                let run_last = live_opts.get(index).is_some_and(|opts| opts.run_last);
                let target = if !run_last {
                    &mut ordinary
                } else if is_builtin {
                    &mut builtin_last
                } else {
                    &mut third_party_last
                };
                target.push((e.identity.path.clone(), handler));
            }
        }
        ordinary.extend(third_party_last);
        ordinary.extend(builtin_last);
        ordinary
    }
    pub fn get_all_registered_tools(&self) -> Vec<RegisteredTool> {
        // PERF-DIVERGENCE(senpi runner.ts): upstream merges tools with linear name scans per tool; this port indexes the first position per name in a HashMap and moves tools instead of cloning them. Precedence and output order are identical.
        let mut tools: Vec<RegisteredTool> = Vec::new();
        let mut tool_index: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for ext in self.extensions.iter() {
            let mut merged = ext.tools.clone();
            if let Some(live) = self.runtime.live_tools(&ext.identity.path) {
                let mut merged_index: std::collections::HashMap<String, usize> =
                    std::collections::HashMap::new();
                for (index, tool) in merged.iter().enumerate() {
                    merged_index
                        .entry(tool.definition.name.clone())
                        .or_insert(index);
                }
                for tool in live {
                    if let Some(&index) = merged_index.get(&tool.definition.name) {
                        merged[index] = tool;
                    } else {
                        merged_index.insert(tool.definition.name.clone(), merged.len());
                        merged.push(tool);
                    }
                }
            }
            for tool in merged {
                if let Some(&index) = tool_index.get(&tool.definition.name) {
                    let existing = &mut tools[index];
                    if existing.source_info.source == "builtin"
                        && tool.source_info.source != "builtin"
                    {
                        *existing = tool;
                    }
                } else {
                    tool_index.insert(tool.definition.name.clone(), tools.len());
                    tools.push(tool);
                }
            }
        }
        tools
    }
    pub fn get_all_tools(&self) -> Vec<ToolInfo> {
        self.get_all_registered_tools()
            .into_iter()
            .map(|t| normalize_tool_exposure(&t.definition, t.source_info))
            .collect()
    }
    pub fn get_tool_definition(&self, name: &str) -> Option<ToolDefinition> {
        self.extensions.iter().find_map(|extension| {
            // PERF-DIVERGENCE(senpi runner.ts): upstream scans each extension's tool list in place; this port searches the static list by reference and clones only the match instead of cloning the whole Vec. Result is identical.
            match self.runtime.live_tools(&extension.identity.path) {
                Some(live) => live
                    .into_iter()
                    .find(|tool| tool.definition.name == name)
                    .map(|tool| tool.definition),
                None => extension
                    .tools
                    .iter()
                    .find(|tool| tool.definition.name == name)
                    .map(|tool| tool.definition.clone()),
            }
        })
    }
    pub fn get_tool_definition_owned(&self, name: &str) -> Option<ToolDefinition> {
        self.get_all_registered_tools()
            .into_iter()
            .find(|tool| tool.definition.name == name)
            .map(|tool| tool.definition)
    }
    pub fn get_tool_renderers<TState: 'static, TArgs: 'static>(
        &self,
        name: &str,
    ) -> Option<Arc<ToolRenderers<TState, TArgs>>> {
        let selected = self.tool_renderer_owner(name)?;
        self.runtime
            .live_tool_renderer(&selected.identity.path, name)
            .unwrap_or_else(|| selected.tool_renderers.get(name).cloned())?
            .downcast::<ToolRenderers<TState, TArgs>>()
            .ok()
    }
    /// The object-safe erased renderer set for a tool name, over the same canonical per-name
    /// selection as [`Self::get_tool_renderers`].
    pub fn get_erased_tool_renderers(&self, name: &str) -> Option<Arc<dyn ErasedToolRenderers>> {
        let selected = self.tool_renderer_owner(name)?;
        self.runtime
            .live_erased_tool_renderer(&selected.identity.path, name)
            .unwrap_or_else(|| selected.erased_tool_renderers.get(name).cloned())
    }
    /// The canonical renderer owner for a tool name: the first extension whose live (else loaded)
    /// tool list has the name, replaced by a later non-builtin owner when the current one is builtin.
    /// Membership is tested without cloning any tool list.
    fn tool_renderer_owner(&self, name: &str) -> Option<&LoadedExtension> {
        let mut selected: Option<&LoadedExtension> = None;
        for extension in self.extensions.iter() {
            let has_tool = self
                .runtime
                .live_tools_contain(&extension.identity.path, name)
                .unwrap_or_else(|| {
                    extension
                        .tools
                        .iter()
                        .any(|tool| tool.definition.name == name)
                });
            if has_tool
                && selected.is_none_or(|current| {
                    current.source_info.source == "builtin"
                        && extension.source_info.source != "builtin"
                })
            {
                selected = Some(extension);
            }
        }
        selected
    }
    pub fn native_tool_renderers_snapshot<TState: 'static, TArgs: 'static>(
        &self,
    ) -> BTreeMap<String, Arc<ToolRenderers<TState, TArgs>>> {
        self.get_all_registered_tools()
            .into_iter()
            .filter_map(|tool| {
                self.get_tool_renderers(&tool.definition.name)
                    .map(|renderers| (tool.definition.name, renderers))
            })
            .collect()
    }
    /// The ONE coherent command snapshot for an extension path: the registrations the loader
    /// committed, unioned with anything a late registration published for the SAME path (the OMO
    /// task component registers its commands at SessionStart through a clone whose
    /// `LoadedExtension` starts empty, and `publish_commands` replaces the whole live list for a
    /// path). A load publishes no commands at all - `commit_registration` flushes only flags,
    /// providers and tool executors - so the loaded commands exist only in
    /// `LoadedExtension.commands` and reading either half alone hides the other. A late entry wins
    /// by name and drops the loaded context handler of that name, so a replaced command can never
    /// dispatch through a stale handler.
    fn live_command_snapshot(
        &self,
        extension: &LoadedExtension,
    ) -> (
        Vec<RegisteredCommand>,
        BTreeMap<String, CommandContextHandler>,
    ) {
        let mut commands = extension.commands.clone();
        let mut handlers = extension.command_context_handlers.clone();
        if let Some((live, live_handlers)) = self.runtime.live_commands(&extension.identity.path) {
            for command in live {
                let name = command.name.clone();
                match commands.iter_mut().find(|existing| existing.name == name) {
                    Some(existing) => {
                        *existing = command;
                        handlers.remove(&name);
                    }
                    None => commands.push(command),
                }
            }
            for (name, handler) in live_handlers {
                handlers.insert(name, handler);
            }
        }
        (commands, handlers)
    }

    /// The coherent argument-completion map for an extension path, derived the same way as the
    /// command snapshot: a late registration that replaces a command also replaces that command's
    /// completions (`register_command` clears them), so the loaded map drops every name the live
    /// list carries before the live map is merged in; otherwise a replaced command with no
    /// completions would keep serving the loaded ones.
    fn command_argument_completions_for(
        &self,
        extension: &LoadedExtension,
    ) -> BTreeMap<String, CommandArgumentCompletions> {
        let mut completions = extension.command_argument_completions.clone();
        if let Some((live, _)) = self.runtime.live_commands(&extension.identity.path) {
            for command in &live {
                completions.remove(&command.name);
            }
        }
        if let Some(live) = self
            .runtime
            .live_command_argument_completions(&extension.identity.path)
        {
            completions.extend(live);
        }
        completions
    }

    pub fn get_registered_commands(&self) -> Vec<ResolvedCommand> {
        let commands: Vec<_> = self
            .extensions
            .iter()
            .flat_map(|e| self.live_command_snapshot(e).0)
            .collect();
        let mut counts = BTreeMap::new();
        for command in &commands {
            *counts.entry(command.name.clone()).or_insert(0usize) += 1;
        }
        let mut seen = BTreeMap::new();
        let mut taken = BTreeSet::new();
        commands
            .into_iter()
            .map(|command| {
                let occurrence = seen.entry(command.name.clone()).or_insert(0usize);
                *occurrence += 1;
                let mut suffix = *occurrence;
                let mut name = if counts[&command.name] > 1 {
                    format!("{}:{suffix}", command.name)
                } else {
                    command.name.clone()
                };
                while taken.contains(&name) {
                    suffix += 1;
                    name = format!("{}:{suffix}", command.name);
                }
                taken.insert(name.clone());
                ResolvedCommand {
                    command: command.clone(),
                    invocation_name: name,
                }
            })
            .collect()
    }
    pub fn get_command(&self, name: &str) -> Option<ResolvedCommand> {
        self.get_registered_commands()
            .into_iter()
            .find(|c| c.invocation_name == name)
    }
    pub async fn get_command_argument_completions(
        &self,
        name: &str,
        prefix: &str,
    ) -> Result<Option<Vec<AutocompleteItem>>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let resolved = self
            .get_command(name)
            .ok_or_else(|| ExtensionFailure::new(format!("Unknown extension command: {name}")))?;
        let completions = self
            .extensions
            .iter()
            .find_map(|extension| {
                let commands = self.live_command_snapshot(extension).0;
                commands
                    .iter()
                    .any(|command| Arc::ptr_eq(&command.handler, &resolved.command.handler))
                    .then(|| self.command_argument_completions_for(extension))
            })
            .and_then(|completions| completions.get(&resolved.command.name).cloned());
        let result = match completions {
            Some(completions) => completions(prefix).await?,
            None => None,
        };
        self.runtime.assert_active()?;
        Ok(result)
    }
    pub fn get_flags(&self) -> BTreeMap<String, ExtensionFlag> {
        let mut flags = BTreeMap::new();
        for ext in self.extensions.iter() {
            for flag in self
                .runtime
                .live_flags(&ext.identity.path)
                .unwrap_or_else(|| ext.flags.clone())
            {
                flags.entry(flag.name.clone()).or_insert(flag);
            }
        }
        flags
    }
    pub fn get_registered_mcp_servers(&self) -> Vec<RegisteredMcpServerDeclaration> {
        self.runtime.mcp_registry().declarations()
    }
    pub fn get_mcp_server_diagnostics(&self) -> Vec<String> {
        let mut owners: BTreeMap<String, &str> = BTreeMap::new();
        let mut warnings = Vec::new();
        for ext in self.extensions.iter() {
            for server in self
                .runtime
                .live_mcp_servers(&ext.identity.path)
                .unwrap_or_else(|| ext.mcp_servers.clone())
            {
                if let Some(owner) = owners.get(server.name.as_str()) {
                    warnings.push(format!("MCP server '{}' declared by both {} and {}; keeping first declaration from {}.", server.name, owner, ext.identity.path, owner));
                } else {
                    owners.insert(server.name, &ext.identity.path);
                }
            }
        }
        warnings
    }
    pub fn get_message_renderer(&self, custom_type: &str) -> Option<MessageRenderer> {
        self.get_message_renderer_owned(custom_type)
    }
    pub fn get_message_renderer_owned(&self, custom_type: &str) -> Option<MessageRenderer> {
        self.extensions.iter().find_map(|extension| {
            self.runtime
                .live_message_renderers(&extension.identity.path)
                .unwrap_or_else(|| extension.message_renderers.clone())
                .get(custom_type)
                .cloned()
        })
    }
    pub fn get_entry_renderer_owned(
        &self,
        custom_type: &str,
    ) -> Option<(EntryRenderer, Option<EntryRendererOptions>)> {
        self.extensions.iter().find_map(|extension| {
            match self.runtime.live_entry_renderers(&extension.identity.path) {
                Some(renderers) => renderers.get(custom_type).cloned(),
                None => extension
                    .entry_renderers
                    .get(custom_type)
                    .cloned()
                    .map(|renderer| {
                        (
                            renderer,
                            extension.entry_renderer_options.get(custom_type).cloned(),
                        )
                    }),
            }
        })
    }
    pub fn get_entry_renderer(&self, custom_type: &str) -> Option<EntryRenderer> {
        self.get_entry_renderer_owned(custom_type)
            .map(|(renderer, _)| renderer)
    }
    pub fn get_entry_renderer_options(&self, custom_type: &str) -> Option<EntryRendererOptions> {
        self.get_entry_renderer_owned(custom_type)
            .and_then(|(_, options)| options)
    }
    pub fn get_filesystem_policy_denied_roots(&self) -> Vec<std::path::PathBuf> {
        self.extensions
            .iter()
            .flat_map(|extension| {
                self.runtime
                    .live_filesystem_policies(&extension.identity.path)
                    .unwrap_or_else(|| extension.filesystem_policies.clone())
            })
            .flat_map(|policy| policy.denied_roots.unwrap_or_default())
            .collect()
    }

    pub async fn emit(&mut self, event: ExtensionEvent) -> Result<EventResult, ExtensionFailure> {
        // Turns a session_start handler requests stay held until every handler has returned
        // (senpi extensions/runner.js:1329-1331).
        if event.kind() == EventKind::SessionStart {
            let gate = std::sync::Arc::clone(&self.session_start_turns);
            return gate.dispatch(Box::pin(self.dispatch_emit(event))).await;
        }
        self.dispatch_emit(event).await
    }

    fn finish_emit_result(
        event: ExtensionEvent,
        kind: EventKind,
        mut boundary: maho_ext_api::BoundaryResult,
        result: EventResult,
    ) -> Result<EventResult, ExtensionFailure> {
        if let ExtensionEvent::AgentBeforeSettle {
            entries,
            should_continue,
            ..
        } = event
        {
            boundary.entries = Some(
                entries
                    .into_iter()
                    .map(serde_json::from_value)
                    .collect::<Result<_, _>>()
                    .map_err(|error| {
                        ExtensionFailure::new(format!("invalid boundary draft: {error}"))
                    })?,
            );
            boundary.should_continue = Some(should_continue);
        }
        if matches!(kind, EventKind::TurnEnd | EventKind::AgentBeforeSettle) {
            return Ok(EventResult::Boundary(boundary));
        }
        Ok(result)
    }

    async fn dispatch_emit(
        &mut self,
        event: ExtensionEvent,
    ) -> Result<EventResult, ExtensionFailure> {
        self.runtime.assert_active()?;
        let kind = event.kind();
        if kind == EventKind::SessionShutdown {
            return Box::pin(self.dispatch_session_shutdown(event)).await;
        }
        let handlers = self.handlers(kind);
        if handlers.is_empty() {
            return Self::finish_emit_result(
                event,
                kind,
                maho_ext_api::BoundaryResult::default(),
                EventResult::None,
            );
        }
        Box::pin(self.dispatch_emit_handlers(event, kind, handlers)).await
    }

    async fn dispatch_emit_handlers(
        &mut self,
        mut event: ExtensionEvent,
        kind: EventKind,
        handlers: PreIndexedHandlers,
    ) -> Result<EventResult, ExtensionFailure> {
        let mut result = EventResult::None;
        let mut boundary = maho_ext_api::BoundaryResult::default();
        let budgeted = self.handler_budget_for(kind);
        for (path, handler) in handlers.iter() {
            let context = Box::new(self.create_context_for_extension(Some(path))?);
            let handled = if let Some((budget, waits, scope)) = &budgeted {
                let outcome = handler_budget::run_budgeted_handler(
                    path,
                    kind.as_str(),
                    *budget,
                    Some((waits.as_ref(), *scope)),
                    self.handler_stall_listener.as_ref(),
                    handler(&mut event, &context),
                )
                .await;
                match outcome {
                    handler_budget::BudgetedHandlerOutcome::Settled(result) => result,
                    handler_budget::BudgetedHandlerOutcome::Stopped(verdict) => {
                        self.runtime.assert_active()?;
                        self.report_stopped_handler(path, kind, verdict, *budget);
                        continue;
                    }
                }
            } else {
                handler(&mut event, &context).await
            };
            self.runtime.assert_active()?;
            match handled {
                Ok(EventResult::Boundary(next))
                    if matches!(kind, EventKind::TurnEnd | EventKind::AgentBeforeSettle) =>
                {
                    if let ExtensionEvent::AgentBeforeSettle {
                        entries,
                        should_continue,
                        ..
                    } = &mut event
                    {
                        for draft in next.entries.unwrap_or_default() {
                            entries.push(
                                serde_json::to_value(draft)
                                    .map_err(|error| ExtensionFailure::new(error.to_string()))?,
                            );
                        }
                        *should_continue |= next.should_continue == Some(true);
                    } else {
                        boundary
                            .entries
                            .get_or_insert_with(Vec::new)
                            .extend(next.entries.unwrap_or_default());
                        if next.should_continue == Some(true) {
                            boundary.should_continue = Some(true);
                        }
                    }
                }
                Ok(next) => {
                    if kind.is_session_before()
                        && let EventResult::SessionBefore(before) = &next
                    {
                        let cancel = before.cancel == Some(true);
                        result = next;
                        if cancel {
                            return Ok(result);
                        }
                    }
                }
                Err(error) => self.report(path, kind, error),
            }
        }
        Self::finish_emit_result(event, kind, boundary, result)
    }
    async fn dispatch_session_shutdown(
        &mut self,
        event: ExtensionEvent,
    ) -> Result<EventResult, ExtensionFailure> {
        let kind = EventKind::SessionShutdown;
        if self.has_handlers(kind)
            && let Some(resolve) = &self.shutdown_budget
        {
            (self.shutdown_warn_ms, self.shutdown_timeout_ms) = resolve();
        }
        let quit_deadline = match &event {
            ExtensionEvent::SessionShutdown(shutdown) if shutdown.reason == SessionReason::Quit => {
                let requested = self
                    .process_exit_requested_at
                    .lock()
                    .ok()
                    .and_then(|requested| *requested);
                let total = self
                    .shutdown_quit_budget
                    .as_ref()
                    .map_or(2_000, |resolve| resolve());
                requested.filter(|_| total > 0).map(|requested| {
                    shutdown_quit_budget::QuitDeadline::new(
                        total,
                        std::time::Instant::now,
                        requested,
                    )
                })
            }
            _ => None,
        };
        let (base_warn_ms, base_timeout_ms) = (self.shutdown_warn_ms, self.shutdown_timeout_ms);
        let mut groups: Vec<(String, Vec<ExtensionHandler>)> = Vec::new();
        for (path, handler) in self.handlers(kind).iter() {
            if let Some((_, list)) = groups.iter_mut().find(|(existing, _)| existing == path) {
                list.push(handler.clone());
            } else {
                groups.push((path.clone(), vec![handler.clone()]));
            }
        }
        let mut prepared = Vec::with_capacity(groups.len());
        for (path, handlers) in groups {
            let context = self.create_context_for_extension(Some(&path))?;
            prepared.push((path, context, handlers));
        }
        let warning_listener = self.warning_listener.clone();
        let runtime = self.runtime.clone();
        let futures: Vec<ShutdownGroupFuture<'_>> = prepared
            .into_iter()
            .map(|(path, context, handlers)| {
                let warning_listener = warning_listener.clone();
                let runtime = runtime.clone();
                let quit_deadline = quit_deadline.as_ref();
                let mut group_event = event.clone();
                let future: ShutdownGroupFuture<'_> = Box::pin(async move {
                    let mut group_warnings = Vec::new();
                    let mut group_errors = Vec::new();
                    for handler in handlers {
                        let (warn_ms, timeout_ms, ends_at_quit_deadline) = if let Some(deadline) =
                            quit_deadline
                        {
                            let quit = deadline.budget_for(shutdown_quit_budget::HandlerBudget {
                                warn_ms: base_warn_ms,
                                timeout_ms: base_timeout_ms,
                            });
                            (
                                quit.budget.warn_ms,
                                quit.budget.timeout_ms,
                                quit.ends_at_quit_deadline,
                            )
                        } else {
                            (base_warn_ms, base_timeout_ms, false)
                        };
                        let outcome = Box::pin(run_shutdown_handler(
                            &path,
                            &mut group_event,
                            &context,
                            &handler,
                            warn_ms,
                            timeout_ms,
                            ends_at_quit_deadline,
                            warning_listener.as_ref(),
                            &mut group_warnings,
                        ))
                        .await;
                        if let Err(active_err) = runtime.assert_active() {
                            return (path, group_warnings, group_errors, Err(active_err));
                        }
                        if let Err(error) = outcome {
                            group_errors.push(error);
                        }
                    }
                    (path, group_warnings, group_errors, Ok(()))
                });
                future
            })
            .collect();
        let results = join_all_pinned(futures).await;
        let mut active_failure: Option<ExtensionFailure> = None;
        for (path, warnings, errors, active) in results {
            self.warnings.extend(warnings);
            for error in errors {
                self.report(&path, kind, error);
            }
            if active_failure.is_none()
                && let Err(err) = active
            {
                active_failure = Some(err);
            }
        }
        if let Some(error) = active_failure {
            return Err(error);
        }
        self.runtime.assert_active()?;
        Ok(EventResult::None)
    }
    async fn run_shutdown(
        &mut self,
        path: &str,
        event: &mut ExtensionEvent,
        context: &ExtensionContext,
        handler: &ExtensionHandler,
        ends_at_quit_deadline: bool,
    ) -> Result<EventResult, ExtensionFailure> {
        run_shutdown_handler(
            path,
            event,
            context,
            handler,
            self.shutdown_warn_ms,
            self.shutdown_timeout_ms,
            ends_at_quit_deadline,
            self.warning_listener.as_ref(),
            &mut self.warnings,
        )
        .await
    }
    pub async fn emit_session_move(
        &mut self,
        mut event: ExtensionEvent,
    ) -> Result<Vec<ExtensionError>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let kind = event.kind();
        if !matches!(
            kind,
            EventKind::SessionMoveExport | EventKind::SessionMoveImport
        ) {
            return Err(ExtensionFailure::new("Expected a session move event"));
        }
        if let Some(budget) = &self.shutdown_budget {
            (self.shutdown_warn_ms, self.shutdown_timeout_ms) = budget();
        }
        let mut failures = Vec::new();
        for (path, handler) in self.handlers(kind).iter() {
            let context = self.create_context_for_extension(Some(path))?;
            if let Err(error) = self
                .run_shutdown(path, &mut event, &context, handler, false)
                .await
            {
                failures.push(ExtensionError {
                    extension_path: path.clone(),
                    event: kind.as_str().into(),
                    error: error.message.clone(),
                    stack: error.stack.clone(),
                });
                self.report(path, kind, error);
            }
        }
        Ok(failures)
    }

    pub async fn emit_before_agent_start(
        &mut self,
        event: BeforeAgentStartEvent,
    ) -> Result<Option<BeforeAgentStartCombinedResult>, ExtensionFailure> {
        self.emit_before_agent_start_observed(event, None).await
    }

    pub async fn emit_before_agent_start_observed(
        &mut self,
        event: BeforeAgentStartEvent,
        observe: Option<&PromptStartObserver<'_>>,
    ) -> Result<Option<BeforeAgentStartCombinedResult>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut event = ExtensionEvent::BeforeAgentStart(event);
        let mut combined = BeforeAgentStartCombinedResult::default();
        let handlers = self.handlers(EventKind::BeforeAgentStart);
        if handlers.is_empty() {
            return Ok(None);
        }
        for (path, handler) in handlers.iter() {
            let mut context = Box::new(self.create_context_for_extension(Some(path))?);
            if let ExtensionEvent::BeforeAgentStart(current) = &event {
                let prompt = current.system_prompt.clone();
                context.get_system_prompt_fn = Arc::new(move || prompt.clone());
            }
            let before = match &event {
                ExtensionEvent::BeforeAgentStart(current) => current.system_prompt.clone(),
                _ => String::new(),
            };
            let mut parts = None;
            let mut placed = None;
            let outcome = handler(&mut event, &context).await;
            if let Ok(EventResult::BeforeAgentStartPlaced(_, placement)) = &outcome {
                placed = Some(*placement);
            }
            match outcome {
                Ok(
                    EventResult::BeforeAgentStart(next)
                    | EventResult::BeforeAgentStartPlaced(next, _),
                ) => {
                    let placement = placed.take();
                    parts = next.system_prompt_parts;
                    if let Some(message) = next.message {
                        if placement == Some(BeforeAgentStartPlacement::BeforePrompt) {
                            combined.before_prompt_messages.push(message);
                        } else {
                            combined.messages.push(message);
                        }
                    }
                    if let Some(prompt) = next.system_prompt {
                        if let ExtensionEvent::BeforeAgentStart(current) = &mut event {
                            current.system_prompt = prompt.clone();
                        }
                        combined.system_prompt = Some(prompt);
                        combined.system_prompt_parts = parts.clone();
                    }
                }
                Ok(_) => {}
                Err(error) => self.report(path, EventKind::BeforeAgentStart, error),
            }
            if let ExtensionEvent::BeforeAgentStart(current) = &event
                && current.preview
                && let Some(observe) = observe
            {
                observe(path, &before, &current.system_prompt, parts.as_deref());
            }
            self.runtime.assert_active()?;
        }
        Ok(
            if combined.messages.is_empty()
                && combined.before_prompt_messages.is_empty()
                && combined.system_prompt.is_none()
            {
                None
            } else {
                Some(combined)
            },
        )
    }
    pub async fn emit_input(
        &mut self,
        input: InputEvent,
    ) -> Result<InputEventResult, ExtensionFailure> {
        self.runtime.assert_active()?;
        let original_text = input.text.clone();
        let original_images = input.images.clone();
        let handlers = self.handlers(EventKind::Input);
        if handlers.is_empty() {
            return Ok(InputEventResult::Continue);
        }
        let mut event = ExtensionEvent::Input(input);
        for (path, handler) in handlers.iter() {
            let context = Box::new(self.create_context_for_extension(Some(path))?);
            let result = handler(&mut event, &context).await;
            self.runtime.assert_active()?;
            match result {
                Ok(EventResult::Input(InputEventResult::Handled)) => {
                    return Ok(InputEventResult::Handled);
                }
                Ok(EventResult::Input(InputEventResult::Transform { text, images })) => {
                    if let ExtensionEvent::Input(current) = &mut event {
                        current.text = text;
                        if images.is_some() {
                            current.images = images;
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => self.report(path, EventKind::Input, error),
            }
        }
        if let ExtensionEvent::Input(current) = event {
            return Ok(
                if current.text != original_text || current.images != original_images {
                    InputEventResult::Transform {
                        text: current.text,
                        images: current.images,
                    }
                } else {
                    InputEventResult::Continue
                },
            );
        }
        Err(ExtensionFailure::new("input handler replaced event kind"))
    }
    pub async fn emit_model_select(
        &mut self,
        event: ModelSelectEvent,
    ) -> Result<Option<ModelSelectEventResult>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut event = ExtensionEvent::ModelSelect(event);
        let mut combined: Option<ModelSelectEventResult> = None;
        for (path, handler) in self.handlers(EventKind::ModelSelect).iter() {
            let context = self.create_context_for_extension(Some(path))?;
            if let ExtensionEvent::ModelSelect(current) = &mut event {
                current.system_prompt_options = context.get_system_prompt_options();
            }
            match handler(&mut event, &context).await {
                Ok(EventResult::ModelSelect(next))
                    if next.system_prompt.is_some() || next.system_prompt_name.is_some() =>
                {
                    let result = combined.get_or_insert_with(Default::default);
                    if next.system_prompt.is_some() {
                        result.system_prompt = next.system_prompt;
                    }
                    if next.system_prompt_name.is_some() {
                        result.system_prompt_name = next.system_prompt_name;
                    }
                }
                Ok(_) => {}
                Err(error) => self.report(path, EventKind::ModelSelect, error),
            }
            self.runtime.assert_active()?;
        }
        Ok(combined)
    }
    pub async fn emit_message_end(
        &mut self,
        message: AgentMessage,
    ) -> Result<Option<AgentMessage>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let handlers = self.handlers(EventKind::MessageEnd);
        if handlers.is_empty() {
            return Ok(None);
        }
        let mut current_message = message;
        let mut modified = false;
        let budgeted = self.handler_budget_for(EventKind::MessageEnd);
        for (path, handler) in handlers.iter() {
            let context = Box::new(self.create_context_for_extension(Some(path))?);
            let mut event = ExtensionEvent::MessageEnd {
                message: current_message.clone(),
            };
            let handled = match &budgeted {
                Some((budget, waits, scope)) => {
                    let outcome = handler_budget::run_budgeted_handler(
                        path,
                        EventKind::MessageEnd.as_str(),
                        *budget,
                        Some((waits.as_ref(), *scope)),
                        self.handler_stall_listener.as_ref(),
                        handler(&mut event, &context),
                    )
                    .await;
                    match outcome {
                        handler_budget::BudgetedHandlerOutcome::Settled(result) => result,
                        handler_budget::BudgetedHandlerOutcome::Stopped(verdict) => {
                            self.runtime.assert_active()?;
                            self.report_stopped_handler(
                                path,
                                EventKind::MessageEnd,
                                verdict,
                                *budget,
                            );
                            continue;
                        }
                    }
                }
                None => handler(&mut event, &context).await,
            };
            match handled {
                Ok(EventResult::MessageEnd {
                    message: Some(next),
                }) => {
                    if next.role() != current_message.role() {
                        self.report(
                            path,
                            EventKind::MessageEnd,
                            ExtensionFailure::new(
                                "message_end handlers must return a message with the same role",
                            ),
                        );
                    } else {
                        current_message = next;
                        modified = true;
                    }
                }
                Ok(_) => {}
                Err(error) => self.report(path, EventKind::MessageEnd, error),
            }
            self.runtime.assert_active()?;
        }
        Ok(modified.then_some(current_message))
    }
    /// `entry_ids` stamps each message with its session entry (senpi `emitContext` copying
    /// `getSessionContextEntryId` onto the cloned messages); missing positions are unstamped.
    pub async fn emit_context(
        &mut self,
        messages: &[AgentMessage],
        entry_ids: ContextEntryIds,
        exclude_path: Option<&str>,
    ) -> Result<Vec<AgentMessage>, ExtensionFailure> {
        self.emit_context_owned(messages.to_vec(), entry_ids, exclude_path)
            .await
            .map_err(|failure| failure.error)
    }
    pub async fn emit_context_owned(
        &mut self,
        messages: Vec<AgentMessage>,
        entry_ids: ContextEntryIds,
        exclude_path: Option<&str>,
    ) -> Result<Vec<AgentMessage>, OwnedContextDispatchError> {
        self.emit_context_owned_from(messages, entry_ids, exclude_path, ContextEventSource::Agent)
            .await
    }
    pub async fn emit_context_owned_from(
        &mut self,
        messages: Vec<AgentMessage>,
        entry_ids: ContextEntryIds,
        exclude_path: Option<&str>,
        source: ContextEventSource,
    ) -> Result<Vec<AgentMessage>, OwnedContextDispatchError> {
        if let Err(error) = self.runtime.assert_active() {
            return Err(OwnedContextDispatchError { messages, error });
        }
        if !self.has_handlers(EventKind::Context) {
            return Ok(messages);
        }
        let raw_handlers = self.raw_handlers(EventKind::Context);
        let handlers: Vec<_> = raw_handlers
            .iter()
            .map(|(path, handler)| {
                (
                    path.clone(),
                    with_provider_exclude_path(path.clone(), handler.clone()),
                )
            })
            .collect();
        if handlers.is_empty() {
            return Ok(messages);
        }
        let read_only = raw_handlers.iter().all(|(path, handler)| {
            if exclude_path == Some(path.as_str()) {
                return true;
            }
            let Some(extension) = self
                .extensions
                .iter()
                .find(|extension| extension.identity.path == *path)
            else {
                return false;
            };
            let loaded = extension
                .handlers
                .get(&EventKind::Context)
                .map_or(&[][..], Vec::as_slice);
            let loaded_options = extension
                .handler_options
                .get(&EventKind::Context)
                .map_or(&[][..], Vec::as_slice);
            if let Some(index) = loaded
                .iter()
                .position(|candidate| Arc::ptr_eq(candidate, handler))
            {
                return loaded_options
                    .get(index)
                    .and_then(|options| options.mutates_messages)
                    == Some(false);
            }
            let Some((live, live_options)) = self
                .runtime
                .live_handlers_with_options(path, EventKind::Context)
            else {
                return false;
            };
            live.iter()
                .position(|candidate| Arc::ptr_eq(candidate, handler))
                .and_then(|index| live_options.get(index))
                .and_then(|options| options.mutates_messages)
                == Some(false)
        });
        // The dispatch-time messages, kept when a handler may mutate them: the error fallback and
        // the original the entry stamps are computed over, even after an in-place edit.
        let mut fallback = (!read_only).then(|| Arc::new(messages.clone()));
        let mut entry_ids = entry_ids;
        if let Some(original) = &fallback {
            entry_ids.set_original(Arc::clone(original));
        }
        let mut event = ExtensionEvent::Context {
            messages,
            entry_ids,
            source,
        };
        for (path, handler) in handlers {
            if exclude_path == Some(path.as_str()) {
                continue;
            }
            let context = match self.create_context_for_extension(Some(&path)) {
                Ok(context) => context,
                Err(error) => {
                    let current = context_event_messages(event);
                    return Err(OwnedContextDispatchError {
                        messages: fallback.take().map_or(current, Arc::unwrap_or_clone),
                        error,
                    });
                }
            };
            match handler(&mut event, &context).await {
                Ok(EventResult::Context {
                    messages: Some(next),
                }) => {
                    if let ExtensionEvent::Context {
                        messages,
                        entry_ids,
                        ..
                    } = &mut event
                    {
                        let previous = std::mem::replace(messages, next);
                        entry_ids.replace(previous, messages);
                    }
                }
                Ok(_) => {}
                Err(error) => self.report(&path, EventKind::Context, error),
            }
            if let Err(error) = self.runtime.assert_active() {
                let current = context_event_messages(event);
                return Err(OwnedContextDispatchError {
                    messages: fallback.take().map_or(current, Arc::unwrap_or_clone),
                    error,
                });
            }
        }
        if let ExtensionEvent::Context { messages, .. } = event {
            return Ok(messages);
        }
        let current = context_event_messages(event);
        Err(OwnedContextDispatchError {
            messages: fallback.map_or(current, Arc::unwrap_or_clone),
            error: ExtensionFailure::new("context handler replaced event kind"),
        })
    }
    pub async fn emit_before_provider_request(
        &mut self,
        payload: JsonValue,
        exclude_path: Option<&str>,
    ) -> Result<JsonValue, ExtensionFailure> {
        self.emit_before_provider_request_with_metadata(payload, None, None, exclude_path)
            .await
    }
    pub async fn emit_before_provider_request_with_metadata(
        &mut self,
        payload: JsonValue,
        model: Option<Model>,
        headers: Option<BTreeMap<String, Option<String>>>,
        exclude_path: Option<&str>,
    ) -> Result<JsonValue, ExtensionFailure> {
        self.runtime.assert_active()?;
        let mut event = ExtensionEvent::BeforeProviderRequest {
            payload,
            model,
            headers,
        };
        let handlers = self.handlers(EventKind::BeforeProviderRequest);
        if !handlers.is_empty() {
            for (path, handler) in handlers.iter() {
                if exclude_path == Some(path.as_str()) {
                    continue;
                }
                let context = Box::new(self.create_context_for_extension(Some(path))?);
                match handler(&mut event, &context).await {
                    Ok(EventResult::ProviderPayload(next)) => {
                        if let ExtensionEvent::BeforeProviderRequest { payload, .. } = &mut event {
                            *payload = next;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => self.report(path, EventKind::BeforeProviderRequest, error),
                }
                self.runtime.assert_active()?;
            }
        }
        if let ExtensionEvent::BeforeProviderRequest { mut payload, .. } = event {
            if let Some(object) = payload.as_object_mut() {
                for key in [
                    "server_search_fallback",
                    "__senpi_server_search_fallback",
                    "server_search_disabled",
                    "__senpi_server_search_disabled",
                ] {
                    object.remove(key);
                }
            }
            return Ok(payload);
        }
        Err(ExtensionFailure::new(
            "provider handler replaced event kind",
        ))
    }
    pub async fn emit_before_provider_headers(
        &mut self,
        headers: BTreeMap<String, Option<String>>,
    ) -> Result<BTreeMap<String, Option<String>>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let handlers = self.handlers(EventKind::BeforeProviderHeaders);
        if handlers.is_empty() {
            return Ok(headers);
        }
        let mut event = ExtensionEvent::BeforeProviderHeaders { headers };
        for (path, handler) in handlers.iter() {
            let context = Box::new(self.create_context_for_extension(Some(path))?);
            if let Err(error) = handler(&mut event, &context).await {
                self.report(path, EventKind::BeforeProviderHeaders, error);
            }
            self.runtime.assert_active()?;
        }
        if let ExtensionEvent::BeforeProviderHeaders { headers } = event {
            return Ok(headers);
        }
        Err(ExtensionFailure::new("header handler replaced event kind"))
    }
    pub async fn emit_project_trust(
        &mut self,
        cwd: std::path::PathBuf,
    ) -> Result<Option<ProjectTrustEventResult>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let handlers = self.handlers(EventKind::ProjectTrust);
        if handlers.is_empty() {
            return Ok(None);
        }
        let mut event = ExtensionEvent::ProjectTrust { cwd };
        for (path, handler) in handlers.iter() {
            let context = Box::new(self.create_context_for_extension(Some(path))?);
            let result = handler(&mut event, &context).await;
            self.runtime.assert_active()?;
            match result {
                Ok(EventResult::ProjectTrust(result))
                    if result.trusted != TrustDecision::Undecided =>
                {
                    return Ok(Some(result));
                }
                Ok(_) => {}
                Err(error) => self.report(path, EventKind::ProjectTrust, error),
            }
        }
        Ok(None)
    }
    pub async fn emit_provider_stream_event(
        &mut self,
        provider: String,
        api: String,
        model: String,
        data: JsonValue,
    ) -> Result<(), ExtensionFailure> {
        self.emit(ExtensionEvent::ProviderStreamEvent {
            provider,
            api,
            model,
            data,
        })
        .await?;
        Ok(())
    }
    pub async fn emit_session_control_wake(
        &mut self,
        reason: String,
        reasons: Vec<String>,
        delivery_ids: Option<Vec<String>>,
    ) -> Result<(), ExtensionFailure> {
        self.emit(ExtensionEvent::SessionControlWake {
            reason,
            reasons,
            delivery_ids,
        })
        .await?;
        Ok(())
    }
    pub async fn emit_tool_activated(
        &mut self,
        tool_names: Vec<String>,
    ) -> Result<(), ExtensionFailure> {
        self.emit(ExtensionEvent::ToolActivated { tool_names })
            .await?;
        Ok(())
    }
    pub async fn emit_resources_discover(
        &mut self,
        cwd: std::path::PathBuf,
        reason: SessionReason,
    ) -> Result<DiscoveredResources, ExtensionFailure> {
        self.runtime.assert_active()?;
        let handlers = self.handlers(EventKind::ResourcesDiscover);
        if handlers.is_empty() {
            return Ok(DiscoveredResources::default());
        }
        let mut combined = DiscoveredResources::default();
        for (path, handler) in handlers.iter() {
            let mut event = ExtensionEvent::ResourcesDiscover(ResourcesDiscoverEvent {
                cwd: cwd.clone(),
                reason,
                scoped_entries: true,
            });
            let context = Box::new(self.create_context_for_extension(Some(path))?);
            match handler(&mut event, &context).await {
                Ok(EventResult::ResourcesDiscover(next)) => {
                    let convert = |entries: Vec<ResourceDiscoverEntry>| {
                        entries
                            .into_iter()
                            .map(|e| DiscoveredResourceEntry {
                                path: e.path,
                                scope: e.scope,
                                extension_path: path.clone(),
                            })
                            .collect::<Vec<_>>()
                    };
                    combined.skill_paths.extend(convert(next.skill_paths));
                    combined.prompt_paths.extend(convert(next.prompt_paths));
                    combined.theme_paths.extend(convert(next.theme_paths));
                    combined.hook_paths.extend(convert(next.hook_paths));
                }
                Ok(_) => {}
                Err(error) => self.report(path, EventKind::ResourcesDiscover, error),
            }
            self.runtime.assert_active()?;
        }
        Ok(combined)
    }
    pub async fn emit_user_bash(
        &mut self,
        command: String,
        exclude_from_context: bool,
        cwd: std::path::PathBuf,
    ) -> Result<EventResult, ExtensionFailure> {
        self.runtime.assert_active()?;
        let handlers = self.handlers(EventKind::UserBash);
        if handlers.is_empty() {
            return Ok(EventResult::None);
        }
        let mut event = ExtensionEvent::UserBash {
            command,
            exclude_from_context,
            cwd,
        };
        for (path, handler) in handlers.iter() {
            let context = Box::new(self.create_context_for_extension(Some(path))?);
            let result = handler(&mut event, &context).await;
            self.runtime.assert_active()?;
            match result {
                Ok(EventResult::None) => {}
                Ok(result) => return Ok(result),
                Err(error) => self.report(path, EventKind::UserBash, error),
            }
        }
        Ok(EventResult::None)
    }
    fn begin_hook(
        &mut self,
        path: &str,
        tool_name: &str,
        tool_call_id: &str,
        hook_name: ToolHookName,
        context: &mut ExtensionContext,
    ) -> HookRun {
        let started_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        let name = match hook_name {
            ToolHookName::PreToolUse => "PreToolUse",
            ToolHookName::PostToolUse => "PostToolUse",
        };
        let base = ToolHookLifecycleEvent {
            hook_run_id: format!("{tool_call_id}:{name}:{}", self.next_hook_index),
            hook_name,
            tool_name: tool_name.into(),
            tool_call_id: tool_call_id.into(),
            extension_path: path.into(),
            status_message: hook_status_message(path, hook_name),
            started_at,
            phase: ToolHookPhase::Start,
        };
        self.next_hook_index = self.next_hook_index.wrapping_add(1);
        if let Some(observer) = &self.hook_observer {
            observer(&base);
        }
        let updates = Arc::new(std::sync::Mutex::new((false, base.status_message.clone())));
        let state = Arc::clone(&updates);
        let observer = self.hook_observer.clone();
        let mut update_event = base.clone();
        update_event.phase = ToolHookPhase::Update;
        context.update_tool_hook_status = Some(Arc::new(move |message| {
            let mut state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.0 {
                return;
            }
            state.1 = sanitize_status(message);
            let mut event = update_event.clone();
            event.status_message = state.1.clone();
            if let Some(observer) = &observer {
                observer(&event);
            }
        }));
        HookRun {
            event: base,
            state: updates,
        }
    }
    fn end_hook(&self, hook: HookRun, status: ToolHookStatus, error_message: Option<String>) {
        let mut event = hook.event;
        let mut state = hook
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.0 = true;
        event.status_message = state.1.clone();
        drop(state);
        event.phase = ToolHookPhase::End {
            completed_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            status,
            error_message,
        };
        if let Some(observer) = &self.hook_observer {
            observer(&event);
        }
    }
    /// Awaits every `provider_login_start` handler in order; a failing handler is reported and the
    /// login goes on (`senpi#4438`).
    pub async fn emit_provider_login_start(&mut self, event: ProviderLoginStartEvent) {
        let mut event = ExtensionEvent::ProviderLoginStart(event);
        for (path, handler) in self.handlers(EventKind::ProviderLoginStart).iter() {
            let context = match self.create_context_for_extension(Some(path)) {
                Ok(context) => context,
                Err(error) => {
                    self.report(path, EventKind::ProviderLoginStart, error);
                    continue;
                }
            };
            if let Err(error) = handler(&mut event, &context).await {
                self.report(path, EventKind::ProviderLoginStart, error);
            }
        }
    }
    pub async fn emit_tool_call(
        &mut self,
        event: &mut ToolCallEvent,
    ) -> Result<Option<ToolCallEventResult>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let handlers = self.handlers(EventKind::ToolCall);
        if handlers.is_empty() {
            return Ok(None);
        }
        let mut current = ExtensionEvent::ToolCall(event.clone());
        let mut combined = None;
        for (path, handler) in handlers.iter() {
            let mut context = Box::new(self.create_context_for_extension(Some(path))?);
            let hook = self.begin_hook(
                path,
                &event.tool_name,
                &event.tool_call_id,
                ToolHookName::PreToolUse,
                &mut context,
            );
            let signal = context.signal.clone();
            let waited = crate::tool_hook_wait::wait_for_tool_hook(
                handler(&mut current, &context),
                signal.as_ref(),
                0,
            )
            .await;
            match waited {
                crate::tool_hook_wait::ToolHookWaitOutcome::Aborted => {
                    self.end_hook(hook, ToolHookStatus::Blocked, None);
                    return Ok(Some(ToolCallEventResult {
                        block: Some(true),
                        reason: Some("Operation aborted".into()),
                        terminate: None,
                    }));
                }
                crate::tool_hook_wait::ToolHookWaitOutcome::TimedOut { .. } => {
                    unreachable!("tool_call hook wait uses timeout_ms = 0")
                }
                crate::tool_hook_wait::ToolHookWaitOutcome::Settled(result) => {
                    let (status, error) = match &result {
                        Err(e) => (ToolHookStatus::Failed, Some(e.message.clone())),
                        Ok(EventResult::ToolCall(r)) if r.block == Some(true) => {
                            (ToolHookStatus::Blocked, None)
                        }
                        Ok(_) => (ToolHookStatus::Completed, None),
                    };
                    self.end_hook(hook, status, error);
                    self.runtime.assert_active()?;
                    if let ExtensionEvent::ToolCall(updated) = &current {
                        *event = updated.clone();
                    }
                    if let EventResult::ToolCall(next) = result? {
                        let blocked = next.block == Some(true);
                        combined = Some(next);
                        if blocked {
                            return Ok(combined);
                        }
                    }
                }
            }
        }
        Ok(combined)
    }
    pub async fn emit_tool_result(
        &mut self,
        event: ToolResultEvent,
    ) -> Result<Option<ToolResultEventResult>, ExtensionFailure> {
        self.runtime.assert_active()?;
        let handlers = self.handlers(EventKind::ToolResult);
        if handlers.is_empty() {
            return Ok(None);
        }
        let tool_name = event.tool_name.clone();
        let tool_call_id = event.tool_call_id.clone();
        let mut current = ExtensionEvent::ToolResult(event);
        let mut modified = false;
        for (path, handler) in handlers.iter() {
            let mut context = Box::new(self.create_context_for_extension(Some(path))?);
            let hook = self.begin_hook(
                path,
                &tool_name,
                &tool_call_id,
                ToolHookName::PostToolUse,
                &mut context,
            );
            // A turn that was already aborted still runs its tool_result handlers (they record the
            // aborted result); only an abort that arrives during the wait ends it (senpi#7069).
            let signal = context
                .signal
                .as_ref()
                .filter(|signal| !signal.is_aborted())
                .cloned();
            let timeout_ms = crate::tool_hook_wait::tool_result_handler_timeout_ms(path);
            let waited = crate::tool_hook_wait::wait_for_tool_hook(
                handler(&mut current, &context),
                signal.as_ref(),
                timeout_ms,
            )
            .await;
            let result = match waited {
                crate::tool_hook_wait::ToolHookWaitOutcome::Aborted => {
                    self.end_hook(hook, ToolHookStatus::Failed, Some("interrupted".into()));
                    self.runtime.assert_active()?;
                    continue;
                }
                crate::tool_hook_wait::ToolHookWaitOutcome::TimedOut { elapsed_ms } => {
                    let message = format!(
                        "handler timed out after {elapsed_ms}ms; the tool result continues without it"
                    );
                    self.end_hook(hook, ToolHookStatus::Failed, Some(message.clone()));
                    self.emit_error(ExtensionError {
                        extension_path: path.clone(),
                        event: EventKind::ToolResult.as_str().into(),
                        error: message,
                        stack: None,
                    });
                    self.runtime.assert_active()?;
                    continue;
                }
                crate::tool_hook_wait::ToolHookWaitOutcome::Settled(result) => result,
            };
            self.end_hook(
                hook,
                if result.is_err() {
                    ToolHookStatus::Failed
                } else {
                    ToolHookStatus::Completed
                },
                result.as_ref().err().map(|e| e.message.clone()),
            );
            self.runtime.assert_active()?;
            match result {
                Ok(EventResult::ToolResult(next)) => {
                    if let ExtensionEvent::ToolResult(event) = &mut current {
                        if let Some(content) = next.content {
                            event.content = content;
                            modified = true;
                        }
                        if let Some(details) = next.details {
                            event.details = Some(details);
                            modified = true;
                        }
                        if let Some(is_error) = next.is_error {
                            event.is_error = is_error;
                            modified = true;
                        }
                        if let Some(usage) = next.usage {
                            event.usage = Some(usage);
                            modified = true;
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => self.report(path, EventKind::ToolResult, error),
            }
        }
        if let ExtensionEvent::ToolResult(event) = current {
            return Ok(modified.then_some(ToolResultEventResult {
                content: Some(event.content),
                details: event.details,
                is_error: Some(event.is_error),
                usage: event.usage,
            }));
        }
        Err(ExtensionFailure::new(
            "tool_result handler replaced event kind",
        ))
    }
}

fn raw_handlers_for_extensions(
    extensions: &[LoadedExtension],
    runtime: &ExtensionRuntime,
    kind: EventKind,
) -> Vec<(String, ExtensionHandler)> {
    let mut out = Vec::new();
    for e in extensions {
        let loaded = e.handlers.get(&kind).map_or(&[][..], Vec::as_slice);
        let live = runtime
            .live_handlers(&e.identity.path, kind)
            .unwrap_or_default();
        if loaded.is_empty() && live.is_empty() {
            continue;
        }
        let start = out.len();
        for handler in loaded {
            out.push((e.identity.path.clone(), handler.clone()));
        }
        for handler in live {
            let ptr = Arc::as_ptr(&handler) as *const ();
            if !out[start..]
                .iter()
                .any(|(_, seen): &(String, ExtensionHandler)| Arc::as_ptr(seen) as *const () == ptr)
            {
                out.push((e.identity.path.clone(), handler));
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_detached_context(
    extensions: &[LoadedExtension],
    runtime: &ExtensionRuntime,
    live_bindings: &Arc<std::sync::Mutex<LiveBindings>>,
    base_context: &Arc<std::sync::Mutex<ExtensionContext>>,
    context_actions: &Arc<std::sync::Mutex<Option<Arc<dyn ExtensionContextActions>>>>,
    reload: &ReloadState,
    models_reload: &ReloadState,
    error_sinks: &Arc<std::sync::Mutex<(Vec<ErrorListener>, Option<ErrorListener>)>>,
) -> Result<ExtensionContext, ExtensionFailure> {
    runtime.assert_active()?;
    let mut context = base_context
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    {
        let live = live_bindings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ui) = &live.ui {
            context.ui = Arc::clone(ui);
        }
        if let Some((mode, has_ui)) = live.mode {
            context.mode = mode;
            context.has_ui = has_ui;
        }
    }
    let actions = context_actions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(actions) = actions {
        let (listeners, session) = {
            let sinks = error_sinks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (sinks.0.clone(), sinks.1.clone())
        };
        let sink: ErrorListener = Arc::new(move |error: &ExtensionError| {
            for listener in listeners.iter().chain(&session) {
                listener(error);
            }
        });
        context.session_manager = Arc::new(ContextSessionManager {
            session: Arc::clone(&context.session_manager),
            actions: Arc::clone(&actions),
            runtime: runtime.clone(),
            reload: Arc::clone(reload),
            models_reload: Arc::clone(models_reload),
            provider_runner: None,
            errors: sink,
        });
        context.compaction_signal = Arc::new(std::sync::Mutex::new(None));
    }
    if let Some(actions) = context.session_manager.extension_context_actions() {
        actions.assert_active()?;
        context.model = actions.get_model();
        context.service_tier = actions.get_service_tier();
        context.effective_service_tier = actions.get_effective_service_tier();
        context.scoped_models = actions.get_scoped_models();
        context.agent_dir = actions.get_agent_dir();
        context.signal = actions.get_signal();
        context.steering_signal = actions.get_steering_signal();
        context.thinking_level = actions.get_thinking_level();
    }
    context.loaded_extension_paths = extensions
        .iter()
        .map(|e| e.identity.resolved_path.clone())
        .collect();
    context.registered_mcp_servers = runtime.mcp_registry().declarations();
    Ok(context)
}

fn report_detached_error(
    error_sinks: &Arc<std::sync::Mutex<(Vec<ErrorListener>, Option<ErrorListener>)>>,
    path: &str,
    kind: EventKind,
    error: ExtensionFailure,
) {
    let err = ExtensionError {
        extension_path: path.into(),
        event: kind.as_str().into(),
        error: error.message,
        stack: error.stack,
    };
    let (listeners, session) = {
        let sinks = error_sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (sinks.0.clone(), sinks.1.clone())
    };
    for listener in listeners.iter().chain(&session) {
        listener(&err);
    }
}

#[allow(clippy::too_many_arguments)]
fn build_provider_login_start_hook(
    extensions: Arc<Vec<LoadedExtension>>,
    _events: EventBus,
    live_bindings: Arc<std::sync::Mutex<LiveBindings>>,
    base_context: Arc<std::sync::Mutex<ExtensionContext>>,
    context_actions: Arc<std::sync::Mutex<Option<Arc<dyn ExtensionContextActions>>>>,
    reload: ReloadState,
    models_reload: ReloadState,
    handle_ledgers: crate::extension_handle_ledger::RunnerHandleLedgers,
    error_sinks: Arc<std::sync::Mutex<(Vec<ErrorListener>, Option<ErrorListener>)>>,
) -> ProviderLoginStartHook {
    Arc::new(move |runtime, event| {
        let extensions = Arc::clone(&extensions);
        let live_bindings = Arc::clone(&live_bindings);
        let base_context = Arc::clone(&base_context);
        let context_actions = Arc::clone(&context_actions);
        let reload = Arc::clone(&reload);
        let models_reload = Arc::clone(&models_reload);
        let handle_ledgers = handle_ledgers.clone();
        let error_sinks = Arc::clone(&error_sinks);
        Box::pin(async move {
            let mut ext_event = ExtensionEvent::ProviderLoginStart(event);
            for (path, handler) in
                raw_handlers_for_extensions(&extensions, &runtime, EventKind::ProviderLoginStart)
            {
                let handler = crate::extension_handle_ledger::owned_by(
                    handle_ledgers.ledger_for(&path),
                    handler,
                );
                let handler = with_provider_exclude_path(path.clone(), handler);
                let context = match build_detached_context(
                    &extensions,
                    &runtime,
                    &live_bindings,
                    &base_context,
                    &context_actions,
                    &reload,
                    &models_reload,
                    &error_sinks,
                ) {
                    Ok(context) => context,
                    Err(error) => {
                        report_detached_error(
                            &error_sinks,
                            &path,
                            EventKind::ProviderLoginStart,
                            error,
                        );
                        continue;
                    }
                };
                if let Err(error) = handler(&mut ext_event, &context).await {
                    report_detached_error(
                        &error_sinks,
                        &path,
                        EventKind::ProviderLoginStart,
                        error,
                    );
                }
            }
            Ok(())
        })
    })
}

#[allow(clippy::too_many_arguments)]
fn build_mcp_change_hook(
    extensions: Arc<Vec<LoadedExtension>>,
    live_bindings: Arc<std::sync::Mutex<LiveBindings>>,
    base_context: Arc<std::sync::Mutex<ExtensionContext>>,
    context_actions: Arc<std::sync::Mutex<Option<Arc<dyn ExtensionContextActions>>>>,
    reload: ReloadState,
    models_reload: ReloadState,
    handle_ledgers: crate::extension_handle_ledger::RunnerHandleLedgers,
    error_sinks: Arc<std::sync::Mutex<(Vec<ErrorListener>, Option<ErrorListener>)>>,
) -> crate::mcp_server_registry::McpChangeListener {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<(
        ExtensionRuntime,
        Vec<maho_ext_api::RegisteredMcpServer>,
    )>();
    let send_errors = Arc::clone(&error_sinks);
    let worker = async move {
        while let Some((runtime, servers)) = receiver.recv().await {
            let mut ext_event = ExtensionEvent::McpServersChange(McpServersChangeEvent { servers });
            for (path, handler) in
                raw_handlers_for_extensions(&extensions, &runtime, EventKind::McpServersChange)
            {
                let handler = crate::extension_handle_ledger::owned_by(
                    handle_ledgers.ledger_for(&path),
                    handler,
                );
                let handler = with_provider_exclude_path(path.clone(), handler);
                let context = match build_detached_context(
                    &extensions,
                    &runtime,
                    &live_bindings,
                    &base_context,
                    &context_actions,
                    &reload,
                    &models_reload,
                    &error_sinks,
                ) {
                    Ok(context) => context,
                    Err(error) => {
                        report_detached_error(
                            &error_sinks,
                            &path,
                            EventKind::McpServersChange,
                            error,
                        );
                        continue;
                    }
                };
                if let Err(error) = handler(&mut ext_event, &context).await {
                    report_detached_error(&error_sinks, &path, EventKind::McpServersChange, error);
                }
            }
        }
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        drop(handle.spawn(worker));
    } else {
        drop(
            std::thread::Builder::new()
                .name("mcp-change-dispatch".into())
                .spawn(move || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("create MCP change dispatch runtime")
                        .block_on(worker);
                })
                .expect("start MCP change dispatch thread"),
        );
    }
    Arc::new(move |runtime, servers| {
        if sender.send((runtime, servers)).is_err() {
            report_detached_error(
                &send_errors,
                RUNTIME_EXTENSION_PATH,
                EventKind::McpServersChange,
                ExtensionFailure::new("MCP change dispatcher stopped"),
            );
        }
    })
}

pub fn format_extension_error_headline(error: &ExtensionError) -> String {
    let path = sanitize_terminal(&error.extension_path);
    let event = sanitize_terminal(&error.event);
    let body = sanitize_terminal(&error.error);
    if path == RUNTIME_EXTENSION_PATH {
        if event.is_empty() {
            format!("Runtime error: {body}")
        } else {
            format!("Runtime error ({event}): {body}")
        }
    } else {
        format!("Extension \"{path}\" error: {body}")
    }
}
fn sanitize_terminal(text: &str) -> String {
    let mut output = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']' | 'P' | '_' | '^' | 'X') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || c == '\u{9c}' {
                            break;
                        }
                        if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) | None => {}
            }
        } else if ch == '\u{9b}' {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else if ch == '\r' {
            output.push('\n');
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
        } else if ch == ' ' || ch == '\t' {
            if !output.ends_with(' ') {
                output.push(' ');
            }
        } else if !ch.is_control() || ch == '\n' {
            output.push(ch);
        }
    }
    output
}
fn bounded_status(message: &str) -> String {
    if message.chars().count() > 79 {
        format!("{}...", message.chars().take(76).collect::<String>())
    } else {
        message.into()
    }
}
fn sanitize_status(message: &str) -> String {
    bounded_status(
        &sanitize_terminal(message)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    )
}
fn hook_status_message(path: &str, hook_name: ToolHookName) -> String {
    match path {
        "<builtin:permission-system>" => "matching project rules".into(),
        "<builtin:bash-timeout>" => "applying bash timeout".into(),
        "<builtin:compaction>" => match hook_name {
            ToolHookName::PreToolUse => "checking compaction state".into(),
            ToolHookName::PostToolUse => "checking tool result size".into(),
        },
        "<builtin:tool-pair-guard>" => "checking tool/result pairs".into(),
        _ => {
            let name = path
                .strip_prefix("<builtin:")
                .and_then(|s| s.strip_suffix('>'))
                .or_else(|| path.strip_prefix('<').and_then(|s| s.strip_suffix('>')))
                .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path));
            let name = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
            bounded_status(&format!("running {name}"))
        }
    }
}

type ShutdownGroupOutcome = (
    String,
    Vec<String>,
    Vec<ExtensionFailure>,
    Result<(), ExtensionFailure>,
);
type ShutdownGroupFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = ShutdownGroupOutcome> + Send + 'a>>;

async fn join_all_pinned(mut pinned: Vec<ShutdownGroupFuture<'_>>) -> Vec<ShutdownGroupOutcome> {
    let mut outputs: Vec<Option<ShutdownGroupOutcome>> = (0..pinned.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut all_done = true;
        for (future, slot) in pinned.iter_mut().zip(outputs.iter_mut()) {
            if slot.is_none() {
                match future.as_mut().poll(cx) {
                    std::task::Poll::Ready(value) => *slot = Some(value),
                    std::task::Poll::Pending => all_done = false,
                }
            }
        }
        if all_done {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    outputs.into_iter().flatten().collect()
}

#[allow(clippy::too_many_arguments)]
async fn run_shutdown_handler(
    path: &str,
    event: &mut ExtensionEvent,
    context: &ExtensionContext,
    handler: &ExtensionHandler,
    warn_ms: u64,
    timeout_ms: u64,
    ends_at_quit_deadline: bool,
    warning_listener: Option<&WarningListener>,
    warnings: &mut Vec<String>,
) -> Result<EventResult, ExtensionFailure> {
    let started_at = std::time::Instant::now();
    let signal = AbortSignal::default();
    match event {
        ExtensionEvent::SessionShutdown(shutdown) => shutdown.signal = Some(signal.clone()),
        ExtensionEvent::SessionMoveExport {
            signal: current, ..
        }
        | ExtensionEvent::SessionMoveImport {
            signal: current, ..
        } => *current = signal.clone(),
        _ => {}
    }
    let future = handler(event, context);
    tokio::pin!(future);
    let warn = tokio::time::sleep(Duration::from_millis(warn_ms));
    tokio::pin!(warn);
    let cap = tokio::time::sleep(Duration::from_millis(timeout_ms));
    tokio::pin!(cap);
    let mut warned = false;
    loop {
        tokio::select! {
            result = &mut future => return result,
            () = &mut warn, if warn_ms > 0 && !warned => {
                warned = true;
                let cap_note = if timeout_ms > 0 { format!(" (hard cap {timeout_ms}ms)") } else { String::new() };
                let message = format!("Extension {path} is still running its session_shutdown handler after {warn_ms}ms{cap_note}.");
                if let Some(listener) = warning_listener { listener(&message); }
                warnings.push(message);
            }
            () = &mut cap, if timeout_ms > 0 => {
                signal.abort();
                if ends_at_quit_deadline {
                    let message = format!("Extension {path} session_shutdown handler overran the quit budget after {}ms; quitting without it.", started_at.elapsed().as_millis());
                    if let Some(listener) = warning_listener { listener(&message); }
                    warnings.push(message);
                    return Ok(EventResult::None);
                }
                return Err(ExtensionFailure::new(format!("handler timed out after {timeout_ms}ms")));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Records every send that actually reaches the wrapped actions.
    #[derive(Default)]
    struct RecordingActions {
        sends: Arc<Mutex<Vec<String>>>,
    }

    impl ExtensionActions for RecordingActions {
        fn send_message(
            &self,
            message: CustomMessage,
            _options: SendMessageOptions,
        ) -> Result<(), ExtensionFailure> {
            self.sends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(message.custom_type);
            Ok(())
        }
        fn send_message_with_receipt(
            &self,
            message: CustomMessage,
            _options: SendMessageOptions,
        ) -> Result<MessageDeliveryReceipt, ExtensionFailure> {
            self.send_message(message, SendMessageOptions::default())?;
            Ok(MessageDeliveryReceipt::delivered())
        }
        fn send_user_message(
            &self,
            _content: UserMessageContent,
            _options: SendUserMessageOptions,
        ) -> Result<(), ExtensionFailure> {
            Ok(())
        }
        fn append_entry(
            &self,
            _custom_type: &str,
            _data: Option<JsonValue>,
        ) -> Result<(), ExtensionFailure> {
            Ok(())
        }
        fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
            Ok(Vec::new())
        }
    }

    fn message() -> CustomMessage {
        CustomMessage {
            custom_type: "lead-poll".into(),
            content: Vec::new(),
            display: false,
            details: None,
        }
    }

    /// senpi gates `sendMessage` on `triggerTurn` (`runner.ts:647-650`). The receipt variant
    /// forwarded straight through, so a `session_start` handler could start a turn immediately
    /// instead of having it held until every handler returned.
    #[tokio::test]
    async fn receipt_send_with_trigger_turn_waits_for_dispatch_to_end() {
        let inner = Arc::new(RecordingActions::default());
        let sends = Arc::clone(&inner.sends);
        let gate = Arc::new(crate::session_start_turn_gate::SessionStartTurnGate::new(
            Arc::new(|_error| {}),
        ));
        let actions = GatedActions {
            inner,
            gate: Arc::clone(&gate),
        };
        let trigger_turn = SendMessageOptions {
            trigger_turn: true,
            ..SendMessageOptions::default()
        };

        let receipt = gate
            .dispatch(async {
                let receipt = actions
                    .send_message_with_receipt(message(), trigger_turn)
                    .expect("admission succeeds while holding");
                assert!(
                    sends
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .is_empty(),
                    "a trigger_turn send must not reach the host during dispatch"
                );
                assert_eq!(receipt.outcome(), None, "the held send has not settled yet");
                receipt
            })
            .await;

        assert_eq!(
            sends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1,
            "dispatch end releases the held send"
        );
        assert_eq!(
            receipt.outcome(),
            Some(Ok(())),
            "the receipt settles from the send"
        );
    }

    /// A send that does not trigger a turn never waits: it is not a turn start.
    #[tokio::test]
    async fn receipt_send_without_trigger_turn_forwards_immediately() {
        let inner = Arc::new(RecordingActions::default());
        let sends = Arc::clone(&inner.sends);
        let gate = Arc::new(crate::session_start_turn_gate::SessionStartTurnGate::new(
            Arc::new(|_error| {}),
        ));
        let actions = GatedActions { inner, gate };

        let receipt = actions
            .send_message_with_receipt(message(), SendMessageOptions::default())
            .expect("a non-triggering send is not gated");

        assert_eq!(
            sends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
        assert_eq!(receipt.outcome(), Some(Ok(())));
    }

    struct BenchSession;
    impl ToolSessionManager for BenchSession {
        fn session_id(&self) -> &str {
            "bench-session"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }
    impl SessionManager for BenchSession {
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
    struct BenchRegistry;
    impl ModelRegistry for BenchRegistry {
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
        fn get_api_key_for_provider<'a>(
            &'a self,
            _: &'a str,
        ) -> ExtensionFuture<'a, Option<String>> {
            Box::pin(async { Ok(None) })
        }
    }
    struct BenchUi;
    impl ExtensionUi for BenchUi {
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
        fn custom(
            &self,
            _: ComponentFactory,
            _: CustomUiOptions,
        ) -> ExtensionFuture<'_, JsonValue> {
            Box::pin(async { Err("UI not available".into()) })
        }
        fn theme(&self) -> Theme {
            Theme::default()
        }
    }

    fn bench_context() -> ExtensionContext {
        ExtensionContext {
            ui: Arc::new(BenchUi),
            mode: ExtensionMode::Print,
            has_ui: false,
            cwd: "/tmp".into(),
            agent_dir: "/tmp/agent".into(),
            session_manager: Arc::new(BenchSession),
            model_registry: Arc::new(BenchRegistry),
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
            get_system_prompt_fn: Arc::new(|| "base".into()),
            get_system_prompt_options_fn: Arc::new(|| BuildSystemPromptOptions {
                cwd: "/tmp".into(),
                ..Default::default()
            }),
            registered_mcp_servers: Vec::new(),
            update_tool_hook_status: None,
            idle_coordinator: None,
            logger: None,
            defer_macrotask: None,
            compaction_signal: Default::default(),
        }
    }

    fn make_test_extension(path: &str, source: &str) -> LoadedExtension {
        LoadedExtension::new(
            path,
            std::path::PathBuf::from("/tmp"),
            SourceInfo {
                path: path.into(),
                source: source.into(),
                ..SourceInfo::default()
            },
        )
    }

    fn make_test_message(text: &str) -> AgentMessage {
        AgentMessage::Llm(Message::User(UserMessage {
            details: None,
            content: UserContent::Text(text.into()),
            timestamp: 0,
        }))
    }

    fn make_bench_runner(
        ext_count: usize,
        msg_update_handlers: usize,
        tool_call_handlers: usize,
    ) -> ExtensionRunner {
        let mut extensions = Vec::with_capacity(ext_count);
        for i in 0..ext_count {
            let path = format!("<builtin:ext-{i:02}>");
            let mut ext = make_test_extension(&path, "builtin");
            if i < msg_update_handlers {
                ext.handlers
                    .entry(EventKind::MessageUpdate)
                    .or_default()
                    .push(Arc::new(|_event, _ctx| {
                        Box::pin(async { Ok(EventResult::None) })
                    }));
            }
            if i < tool_call_handlers {
                ext.handlers
                    .entry(EventKind::ToolCall)
                    .or_default()
                    .push(Arc::new(|_event, _ctx| {
                        Box::pin(async { Ok(EventResult::None) })
                    }));
            }
            extensions.push(ext);
        }
        ExtensionRunner::new(
            extensions,
            ExtensionRuntime::default(),
            EventBus::default(),
            bench_context(),
        )
    }

    /// Reference unindexed implementation matching base commit behavior (linear extension scan,
    /// per-call handler wrapping, and uncached `loaded_extension_paths` rebuild) kept callable
    /// inside tests for before/after benchmarking and invariant parity checks.
    fn base_has_handlers(runner: &ExtensionRunner, kind: EventKind) -> bool {
        runner.extensions.iter().any(|e| {
            e.handlers
                .get(&kind)
                .is_some_and(|handlers| !handlers.is_empty())
                || runner.runtime.has_live_handlers(&e.identity.path, kind)
        })
    }

    fn base_handlers(runner: &ExtensionRunner, kind: EventKind) -> Vec<(String, ExtensionHandler)> {
        runner
            .raw_handlers(kind)
            .into_iter()
            .map(|(path, handler)| {
                let handler = crate::extension_handle_ledger::owned_by(
                    runner.handle_ledgers.ledger_for(&path),
                    handler,
                );
                (path.clone(), with_provider_exclude_path(path, handler))
            })
            .collect()
    }

    fn base_create_context_for_extension(
        runner: &ExtensionRunner,
        _exclude_path: Option<&str>,
    ) -> Result<ExtensionContext, ExtensionFailure> {
        let mut ctx = runner.create_context_for_extension(_exclude_path)?;
        ctx.loaded_extension_paths = runner
            .extensions
            .iter()
            .map(|e| e.identity.resolved_path.clone())
            .collect();
        Ok(ctx)
    }

    async fn base_emit(
        runner: &mut ExtensionRunner,
        mut event: ExtensionEvent,
    ) -> Result<EventResult, ExtensionFailure> {
        runner.runtime.assert_active()?;
        let kind = event.kind();
        let mut result = EventResult::None;
        for (path, handler) in base_handlers(runner, kind) {
            let context = base_create_context_for_extension(runner, Some(&path))?;
            match handler(&mut event, &context).await {
                Ok(EventResult::None) => {}
                Ok(next) => result = next,
                Err(error) => runner.report(&path, kind, error),
            }
        }
        Ok(result)
    }

    async fn base_emit_tool_call(
        runner: &mut ExtensionRunner,
        event: &mut ToolCallEvent,
    ) -> Result<Option<ToolCallEventResult>, ExtensionFailure> {
        runner.runtime.assert_active()?;
        let mut current = ExtensionEvent::ToolCall(event.clone());
        let mut combined = None;
        for (path, handler) in base_handlers(runner, EventKind::ToolCall) {
            let mut context = base_create_context_for_extension(runner, Some(&path))?;
            let hook = runner.begin_hook(
                &path,
                &event.tool_name,
                &event.tool_call_id,
                ToolHookName::PreToolUse,
                &mut context,
            );
            let outcome = handler(&mut current, &context).await;
            runner.end_hook(
                hook,
                if outcome.is_ok() {
                    ToolHookStatus::Completed
                } else {
                    ToolHookStatus::Failed
                },
                outcome.as_ref().err().map(|e| e.message.clone()),
            );
            runner.runtime.assert_active()?;
            match outcome {
                Ok(EventResult::ToolCall(next)) => combined = Some(next),
                Ok(_) => {}
                Err(error) => runner.report(&path, EventKind::ToolCall, error),
            }
        }
        Ok(combined)
    }

    #[tokio::test]
    #[ignore = "manual release benchmark comparing before (base) and after (indexed) in one run"]
    async fn bench_event_dispatch_57_extensions() {
        let mut runner_0 = make_bench_runner(57, 0, 3);
        let mut runner_2 = make_bench_runner(57, 2, 3);
        let msg = make_test_message("hello");
        let mut tc = ToolCallEvent {
            tool_call_id: "tc-1".into(),
            tool_name: "read".into(),
            input: serde_json::json!({"path": "foo.rs"}),
            parent_tool_call_id: None,
        };

        // Warmup both paths
        for _ in 0..50 {
            let _ = base_emit(
                &mut runner_0,
                ExtensionEvent::MessageUpdate {
                    message: msg.clone(),
                    assistant_message_event: JsonValue::Null,
                },
            )
            .await;
            let _ = runner_0
                .emit(ExtensionEvent::MessageUpdate {
                    message: msg.clone(),
                    assistant_message_event: JsonValue::Null,
                })
                .await;
            let _ = base_emit(
                &mut runner_2,
                ExtensionEvent::MessageUpdate {
                    message: msg.clone(),
                    assistant_message_event: JsonValue::Null,
                },
            )
            .await;
            let _ = runner_2
                .emit(ExtensionEvent::MessageUpdate {
                    message: msg.clone(),
                    assistant_message_event: JsonValue::Null,
                })
                .await;
            let _ = base_emit_tool_call(&mut runner_2, &mut tc).await;
            let _ = runner_2.emit_tool_call(&mut tc).await;
        }

        let t0 = std::time::Instant::now();
        let mut has_cnt_before = 0usize;
        for _ in 0..10_000 {
            if base_has_handlers(&runner_0, EventKind::MessageUpdate) {
                has_cnt_before += 1;
            }
        }
        let d_has_0_before = t0.elapsed();

        let t0 = std::time::Instant::now();
        let mut has_cnt_after = 0usize;
        for _ in 0..10_000 {
            if runner_0.has_handlers(EventKind::MessageUpdate) {
                has_cnt_after += 1;
            }
        }
        let d_has_0_after = t0.elapsed();

        let t0 = std::time::Instant::now();
        for _ in 0..10_000 {
            let _ = base_emit(
                &mut runner_0,
                ExtensionEvent::MessageUpdate {
                    message: msg.clone(),
                    assistant_message_event: JsonValue::Null,
                },
            )
            .await;
        }
        let d_msg_10k_0_before = t0.elapsed();

        let t0 = std::time::Instant::now();
        for _ in 0..10_000 {
            let _ = runner_0
                .emit(ExtensionEvent::MessageUpdate {
                    message: msg.clone(),
                    assistant_message_event: JsonValue::Null,
                })
                .await;
        }
        let d_msg_10k_0_after = t0.elapsed();

        let t0 = std::time::Instant::now();
        for _ in 0..10_000 {
            let _ = base_emit(
                &mut runner_2,
                ExtensionEvent::MessageUpdate {
                    message: msg.clone(),
                    assistant_message_event: JsonValue::Null,
                },
            )
            .await;
        }
        let d_msg_10k_2_before = t0.elapsed();

        let t0 = std::time::Instant::now();
        for _ in 0..10_000 {
            let _ = runner_2
                .emit(ExtensionEvent::MessageUpdate {
                    message: msg.clone(),
                    assistant_message_event: JsonValue::Null,
                })
                .await;
        }
        let d_msg_10k_2_after = t0.elapsed();

        let t0 = std::time::Instant::now();
        for _ in 0..1_000 {
            let _ = base_emit_tool_call(&mut runner_2, &mut tc).await;
        }
        let d_tc_1k_before = t0.elapsed();

        let t0 = std::time::Instant::now();
        for _ in 0..1_000 {
            let _ = runner_2.emit_tool_call(&mut tc).await;
        }
        let d_tc_1k_after = t0.elapsed();

        assert_eq!(has_cnt_before, has_cnt_after);
        eprintln!(
            "BENCH_COMPARE has_handlers_10k_0: before={:.3}ms after={:.3}ms",
            d_has_0_before.as_secs_f64() * 1000.0,
            d_has_0_after.as_secs_f64() * 1000.0,
        );
        eprintln!(
            "BENCH_COMPARE msg_update_10k_0h: before={:.3}ms after={:.3}ms",
            d_msg_10k_0_before.as_secs_f64() * 1000.0,
            d_msg_10k_0_after.as_secs_f64() * 1000.0,
        );
        eprintln!(
            "BENCH_COMPARE msg_update_10k_2h: before={:.3}ms after={:.3}ms",
            d_msg_10k_2_before.as_secs_f64() * 1000.0,
            d_msg_10k_2_after.as_secs_f64() * 1000.0,
        );
        eprintln!(
            "BENCH_COMPARE tool_call_1k_3h: before={:.3}ms after={:.3}ms",
            d_tc_1k_before.as_secs_f64() * 1000.0,
            d_tc_1k_after.as_secs_f64() * 1000.0,
        );
    }

    #[test]
    fn event_kind_index_matches_all_and_fits_bitmask() {
        const {
            assert!(EventKind::COUNT <= 64);
        }
        for (idx, kind) in EventKind::ALL.iter().enumerate() {
            assert_eq!(kind.index(), idx);
        }
    }

    #[tokio::test]
    async fn fifty_seven_extensions_ten_thousand_message_updates_dispatch_accurately() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let paths_len = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut extensions = Vec::with_capacity(57);
        for i in 0..57 {
            let path = format!("<builtin:ext-{i:02}>");
            let mut ext = make_test_extension(&path, "builtin");
            if i == 10 || i == 42 {
                let count = Arc::clone(&count);
                let paths_len = Arc::clone(&paths_len);
                ext.handlers
                    .entry(EventKind::MessageUpdate)
                    .or_default()
                    .push(Arc::new(move |_event, ctx| {
                        let count = Arc::clone(&count);
                        let paths_len = Arc::clone(&paths_len);
                        let len = ctx.loaded_extension_paths.len();
                        Box::pin(async move {
                            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            paths_len.store(len, std::sync::atomic::Ordering::Relaxed);
                            Ok(EventResult::None)
                        })
                    }));
            }
            extensions.push(ext);
        }
        let mut runner = ExtensionRunner::new(
            extensions,
            ExtensionRuntime::default(),
            EventBus::default(),
            bench_context(),
        );
        assert_eq!(runner.runtime.live_handlers_generation(), 0);
        assert!(runner.has_handlers(EventKind::MessageUpdate));
        assert!(!runner.has_handlers(EventKind::ToolCall));

        let msg = make_test_message("ok");
        for _ in 0..10_000 {
            runner
                .emit(ExtensionEvent::MessageUpdate {
                    message: msg.clone(),
                    assistant_message_event: JsonValue::Null,
                })
                .await
                .expect("dispatch succeeds");
        }
        assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 20_000);
        assert_eq!(paths_len.load(std::sync::atomic::Ordering::Relaxed), 57);
    }

    #[tokio::test]
    async fn before_agent_start_ordering_parity_static_and_live() {
        let order = Arc::new(Mutex::new(Vec::<String>::new()));
        let make_handler =
            |label: &'static str, order: Arc<Mutex<Vec<String>>>| -> ExtensionHandler {
                Arc::new(move |_event, _ctx| {
                    let order = Arc::clone(&order);
                    Box::pin(async move {
                        order
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(label.to_owned());
                        Ok(EventResult::None)
                    })
                })
            };

        let mut ext_builtin_last = make_test_extension("<builtin:last>", "builtin");
        ext_builtin_last
            .handlers
            .entry(EventKind::BeforeAgentStart)
            .or_default()
            .push(make_handler("builtin-run-last", Arc::clone(&order)));
        ext_builtin_last
            .handler_options
            .entry(EventKind::BeforeAgentStart)
            .or_default()
            .push(ExtensionHandlerOptions {
                run_last: true,
                ..Default::default()
            });

        let mut ext_third_party_last = make_test_extension("/ext/third-party-last.ts", "local");
        ext_third_party_last
            .handlers
            .entry(EventKind::BeforeAgentStart)
            .or_default()
            .push(make_handler("third-party-run-last", Arc::clone(&order)));
        ext_third_party_last
            .handler_options
            .entry(EventKind::BeforeAgentStart)
            .or_default()
            .push(ExtensionHandlerOptions {
                run_last: true,
                ..Default::default()
            });

        let mut ext_ordinary = make_test_extension("<builtin:ordinary>", "builtin");
        ext_ordinary
            .handlers
            .entry(EventKind::BeforeAgentStart)
            .or_default()
            .push(make_handler("ordinary", Arc::clone(&order)));
        ext_ordinary
            .handler_options
            .entry(EventKind::BeforeAgentStart)
            .or_default()
            .push(ExtensionHandlerOptions::default());

        let runtime = ExtensionRuntime::default();
        let mut runner = ExtensionRunner::new(
            vec![ext_builtin_last, ext_third_party_last, ext_ordinary],
            runtime.clone(),
            EventBus::default(),
            bench_context(),
        );

        let make_event = || BeforeAgentStartEvent {
            prompt: "hi".into(),
            trigger: "prompt".into(),
            images: None,
            system_prompt: "sys".into(),
            system_prompt_options: BuildSystemPromptOptions::default(),
            preview: false,
        };
        runner
            .emit_before_agent_start(make_event())
            .await
            .expect("static BeforeAgentStart succeeds");
        assert_eq!(
            *order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec!["ordinary", "third-party-run-last", "builtin-run-last"]
        );

        // Now dynamically register a live third-party ordinary handler and a live third-party run_last handler
        order
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let mut api = ExtensionApi::new(
            make_test_extension("/ext/third-party-last.ts", "local"),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            runtime.clone(),
        );
        api.on_with_options(
            EventKind::BeforeAgentStart,
            make_handler("live-ordinary", Arc::clone(&order)),
            ExtensionHandlerOptions::default(),
        );
        api.on_with_options(
            EventKind::BeforeAgentStart,
            make_handler("live-third-party-last", Arc::clone(&order)),
            ExtensionHandlerOptions {
                run_last: true,
                ..Default::default()
            },
        );
        assert!(runtime.live_handlers_generation() > 0);
        runner
            .emit_before_agent_start(make_event())
            .await
            .expect("live BeforeAgentStart succeeds");
        assert_eq!(
            *order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![
                "live-ordinary",
                "ordinary",
                "third-party-run-last",
                "live-third-party-last",
                "builtin-run-last",
            ]
        );
    }

    #[tokio::test]
    async fn dynamic_live_handler_registration_is_immediately_visible() {
        let runtime = ExtensionRuntime::default();
        let ext = make_test_extension("/ext/dynamic.ts", "local");
        let mut runner = ExtensionRunner::new(
            vec![ext],
            runtime.clone(),
            EventBus::default(),
            bench_context(),
        );
        assert_eq!(runtime.live_handlers_generation(), 0);
        assert!(!runner.has_handlers(EventKind::TurnStart));

        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut api = ExtensionApi::new(
            make_test_extension("/ext/dynamic.ts", "local"),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            runtime.clone(),
        );
        let hits_1 = Arc::clone(&hits);
        api.on(
            EventKind::TurnStart,
            Arc::new(move |_event, _ctx| {
                let hits = Arc::clone(&hits_1);
                Box::pin(async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Ok(EventResult::None)
                })
            }),
        );
        let gen1 = runtime.live_handlers_generation();
        assert!(gen1 > 0);
        assert!(runner.has_handlers(EventKind::TurnStart));
        runner
            .emit(ExtensionEvent::TurnStart {
                turn_index: 0,
                timestamp: 0,
            })
            .await
            .expect("first emit succeeds");
        assert_eq!(hits.load(std::sync::atomic::Ordering::Relaxed), 1);

        // Register a second live handler and confirm immediate visibility without rebuild
        let hits_2 = Arc::clone(&hits);
        api.on(
            EventKind::TurnStart,
            Arc::new(move |_event, _ctx| {
                let hits = Arc::clone(&hits_2);
                Box::pin(async move {
                    hits.fetch_add(10, std::sync::atomic::Ordering::Relaxed);
                    Ok(EventResult::None)
                })
            }),
        );
        assert!(runtime.live_handlers_generation() > gen1);
        runner
            .emit(ExtensionEvent::TurnStart {
                turn_index: 1,
                timestamp: 1,
            })
            .await
            .expect("second emit succeeds");
        assert_eq!(hits.load(std::sync::atomic::Ordering::Relaxed), 12);
    }

    #[tokio::test]
    async fn extension_failure_panic_isolation_and_provider_exclude_path_scoping_parity() {
        let seen_exclude_paths = Arc::new(Mutex::new(Vec::<Option<String>>::new()));

        let mut ext_a = make_test_extension("/ext/a.ts", "local");
        let seen_a = Arc::clone(&seen_exclude_paths);
        ext_a
            .handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(move |_event, _ctx| {
                let seen = Arc::clone(&seen_a);
                Box::pin(async move {
                    let current = PROVIDER_EXCLUDE_PATH.try_with(Clone::clone).ok().flatten();
                    seen.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(current);
                    std::panic::panic_any(ExtensionFailure::new("stale ctx panic"));
                })
            }));

        let mut ext_b = make_test_extension("/ext/b.ts", "local");
        let seen_b = Arc::clone(&seen_exclude_paths);
        ext_b
            .handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(move |_event, _ctx| {
                let seen = Arc::clone(&seen_b);
                Box::pin(async move {
                    let current = PROVIDER_EXCLUDE_PATH.try_with(Clone::clone).ok().flatten();
                    seen.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(current);
                    Ok(EventResult::None)
                })
            }));

        let mut runner = ExtensionRunner::new(
            vec![ext_a, ext_b],
            ExtensionRuntime::default(),
            EventBus::default(),
            bench_context(),
        );
        runner
            .emit(ExtensionEvent::TurnStart {
                turn_index: 0,
                timestamp: 0,
            })
            .await
            .expect("panic with ExtensionFailure is caught and isolated");

        assert_eq!(
            *seen_exclude_paths
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![Some("/ext/a.ts".into()), Some("/ext/b.ts".into())]
        );
        assert_eq!(runner.errors.len(), 1);
        assert_eq!(runner.errors[0].extension_path, "/ext/a.ts");
        assert_eq!(runner.errors[0].error, "stale ctx panic");
    }

    struct MutableTestActions {
        service_tier_reads: std::sync::atomic::AtomicUsize,
        service_tier: Mutex<Option<ServiceTier>>,
        thinking_level: Mutex<Option<ThinkingLevel>>,
        signal: Mutex<Option<AbortSignal>>,
    }

    impl Default for MutableTestActions {
        fn default() -> Self {
            Self {
                service_tier_reads: std::sync::atomic::AtomicUsize::new(0),
                service_tier: Mutex::new(Some(ServiceTier::Flex)),
                thinking_level: Mutex::new(Some(ThinkingLevel::Low)),
                signal: Mutex::new(Some(AbortSignal::default())),
            }
        }
    }

    impl ExtensionSessionSettings for MutableTestActions {
        fn get_retry_fallback_settings(&self) -> RetryFallbackSettings {
            RetryFallbackSettings {
                model_fallback: false,
                chains: BTreeMap::new(),
                revert_policy: FallbackRevertPolicy::Never,
            }
        }
        fn set_fallback_chain<'a>(
            &'a self,
            _: &'a str,
            _: &'a [String],
        ) -> ExtensionFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn remove_fallback_chain<'a>(&'a self, _: &'a str) -> ExtensionFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn set_model_fallback_enabled(&self, _: bool) -> ExtensionFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn set_fallback_revert_policy(&self, _: FallbackRevertPolicy) -> ExtensionFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn reload(&self) -> ExtensionFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn get_fallback_status(&self) -> Option<RetryFallbackStatus> {
            None
        }
    }

    impl ExtensionContextActions for MutableTestActions {
        fn get_model(&self) -> Option<Model> {
            None
        }
        fn get_service_tier(&self) -> Option<ServiceTier> {
            self.service_tier_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            *self
                .service_tier
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
        fn get_scoped_models(&self) -> Vec<ScopedModel> {
            Vec::new()
        }
        fn get_agent_dir(&self) -> std::path::PathBuf {
            "/tmp/agent".into()
        }
        fn is_idle(&self) -> bool {
            true
        }
        fn is_project_trusted(&self) -> bool {
            true
        }
        fn get_signal(&self) -> Option<AbortSignal> {
            self.signal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
        fn get_thinking_level(&self) -> Option<ThinkingLevel> {
            *self
                .thinking_level
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
        fn abort(&self, _source: Option<AbortSource>) {
            if let Some(sig) = self
                .signal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                sig.abort();
            }
        }
        fn has_pending_messages(&self) -> bool {
            false
        }
        fn request_reload(&self) -> ExtensionFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn is_compacting(&self) -> bool {
            false
        }
        fn check_reload_veto(&self) -> ExtensionFuture<'_, ReloadVetoDecision> {
            Box::pin(async {
                Ok(ReloadVetoDecision {
                    cancelled: false,
                    reason: None,
                })
            })
        }
        fn shutdown(&self) {}
        fn get_context_usage(&self) -> Option<ContextUsage> {
            None
        }
        fn get_compaction_settings(&self) -> CompactionSettings {
            CompactionSettings {
                enabled: false,
                reserve_tokens: 0,
                keep_recent_tokens: 0,
            }
        }
        fn get_resolved_compaction_settings(&self) -> Option<ResolvedCompactionSettings> {
            None
        }
        fn get_prompt_cache_safe_wait_seconds(&self) -> Option<f64> {
            None
        }
        fn get_prompt_cache_goal_backstop_max_seconds(&self) -> f64 {
            60.0
        }
        fn get_prompt_cache_keep_alive_settings(&self) -> PromptCacheKeepAliveSettings {
            PromptCacheKeepAliveSettings {
                enabled: false,
                max_requests_per_session: 0,
                max_cost_usd_per_session: 0.0,
                margin_seconds: 0.0,
            }
        }
        fn get_look_at_settings(&self) -> LookAtSettings {
            LookAtSettings {
                enabled: false,
                models: None,
            }
        }
        fn get_ask_user_settings(&self) -> AskUserSettings {
            AskUserSettings {
                enabled: false,
                timeout_minutes: 0.0,
            }
        }
        fn get_image_settings(&self) -> ImageSettings {
            ImageSettings {
                auto_resize: false,
                block_images: false,
            }
        }
        fn session_settings(&self) -> &dyn ExtensionSessionSettings {
            self
        }
        fn compact(&self, _: CompactOptions) {}
        fn prepare_provider_request(
            &self,
            messages: Vec<AgentMessage>,
        ) -> ExtensionFuture<'_, ProviderRequestPreparation> {
            Box::pin(async move {
                Ok(ProviderRequestPreparation {
                    messages,
                    transform_payload: Arc::new(|payload| Box::pin(async move { Ok(payload) })),
                    transform_headers: Arc::new(|headers| Box::pin(async move { Ok(headers) })),
                })
            })
        }
        fn begin_compaction(&self, _: BeginCompactionOptions) -> Option<AbortSignal> {
            None
        }
        fn update_compaction(&self, _: UpdateCompactionOptions) {}
        fn end_compaction(&self, _: EndCompactionOptions) {}
        fn get_message_revision(&self) -> u64 {
            0
        }
        fn apply_compaction(
            &self,
            _: CompactionResult,
            _: ApplyCompactionOptions,
        ) -> ExtensionFuture<'_, ApplyCompactionResult> {
            Box::pin(async { Ok(ApplyCompactionResult::Applied) })
        }
        fn get_system_prompt(&self) -> String {
            "base".into()
        }
        fn get_system_prompt_options(&self) -> BuildSystemPromptOptions {
            BuildSystemPromptOptions::default()
        }
        fn get_loaded_hook_sources(&self) -> LoadedHookSources {
            LoadedHookSources {
                cwd: "/tmp".into(),
                agent_dir: "/tmp/agent".into(),
                global_hooks_path: "/tmp/global".into(),
                project_hooks_path: "/tmp/project".into(),
                global_settings_hooks: None,
                project_settings_hooks: None,
                global_hook_source_paths: vec![],
                project_hook_source_paths: vec![],
                pre_session_hook_source_paths: vec![],
                runtime_hook_source_paths: vec![],
            }
        }
        fn kernel_tools(&self) -> Option<&dyn ExtensionKernelTools> {
            None
        }
    }

    #[tokio::test]
    async fn invariant_handler_order_matches_base_across_static_and_live() {
        let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let make = |label: &'static str, log: Arc<Mutex<Vec<&'static str>>>| -> ExtensionHandler {
            Arc::new(move |_event, _ctx| {
                let log = Arc::clone(&log);
                Box::pin(async move {
                    log.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(label);
                    Ok(EventResult::None)
                })
            })
        };

        let mut ext1 = make_test_extension("/ext/one.ts", "local");
        ext1.handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(make("ext1-static-1", Arc::clone(&log)));
        ext1.handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(make("ext1-static-2", Arc::clone(&log)));

        let mut ext2 = make_test_extension("/ext/two.ts", "local");
        ext2.handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(make("ext2-static-1", Arc::clone(&log)));

        let runtime = ExtensionRuntime::default();
        let mut runner = ExtensionRunner::new(
            vec![ext1, ext2],
            runtime.clone(),
            EventBus::default(),
            bench_context(),
        );

        // Static-only order must match base_emit exactly.
        base_emit(
            &mut runner,
            ExtensionEvent::TurnStart {
                turn_index: 0,
                timestamp: 0,
            },
        )
        .await
        .expect("base emit succeeds");
        let base_static = std::mem::take(
            &mut *log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );

        runner
            .emit(ExtensionEvent::TurnStart {
                turn_index: 0,
                timestamp: 0,
            })
            .await
            .expect("indexed emit succeeds");
        let indexed_static = std::mem::take(
            &mut *log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        assert_eq!(indexed_static, base_static);
        assert_eq!(
            indexed_static,
            vec!["ext1-static-1", "ext1-static-2", "ext2-static-1"]
        );

        // Add live handler to ext1 and verify indexed order matches base_emit exactly.
        let mut api1 = ExtensionApi::new(
            make_test_extension("/ext/one.ts", "local"),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            runtime.clone(),
        );
        api1.on(EventKind::TurnStart, make("ext1-live-1", Arc::clone(&log)));

        base_emit(
            &mut runner,
            ExtensionEvent::TurnStart {
                turn_index: 1,
                timestamp: 1,
            },
        )
        .await
        .expect("base live emit succeeds");
        let base_live = std::mem::take(
            &mut *log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );

        runner
            .emit(ExtensionEvent::TurnStart {
                turn_index: 1,
                timestamp: 1,
            })
            .await
            .expect("indexed live emit succeeds");
        let indexed_live = std::mem::take(
            &mut *log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        assert_eq!(indexed_live, base_live);
        assert_eq!(
            indexed_live,
            vec![
                "ext1-static-1",
                "ext1-static-2",
                "ext1-live-1",
                "ext2-static-1"
            ]
        );
    }

    #[tokio::test]
    async fn invariant_handlers_added_or_removed_during_dispatch_match_base() {
        let runtime = ExtensionRuntime::default();
        let checkpoint = runtime.registration_checkpoint();
        let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));

        let mut ext = make_test_extension("/ext/dyn.ts", "local");
        let rt_in_handler = runtime.clone();
        let log_in_handler = Arc::clone(&log);
        let registered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let registered_flag = Arc::clone(&registered);
        ext.handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(move |_event, _ctx| {
                let rt = rt_in_handler.clone();
                let log = Arc::clone(&log_in_handler);
                let registered = Arc::clone(&registered_flag);
                Box::pin(async move {
                    log.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push("static-h1");
                    if !registered.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        let mut api = ExtensionApi::new(
                            make_test_extension("/ext/dyn.ts", "local"),
                            ExtensionSessionProfile::default(),
                            EventBus::default(),
                            rt,
                        );
                        let log2 = Arc::clone(&log);
                        api.on(
                            EventKind::TurnStart,
                            Arc::new(move |_event, _ctx| {
                                let log2 = Arc::clone(&log2);
                                Box::pin(async move {
                                    log2.lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .push("live-h2");
                                    Ok(EventResult::None)
                                })
                            }),
                        );
                    }
                    Ok(EventResult::None)
                })
            }));

        let mut runner = ExtensionRunner::new(
            vec![ext],
            runtime.clone(),
            EventBus::default(),
            bench_context(),
        );

        // First dispatch: handler 1 registers live-h2 mid-dispatch; matching base snapshot
        // semantics, live-h2 must NOT run in the current dispatch.
        runner
            .emit(ExtensionEvent::TurnStart {
                turn_index: 0,
                timestamp: 0,
            })
            .await
            .expect("first emit succeeds");
        assert_eq!(
            *log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec!["static-h1"]
        );

        // Second dispatch: live-h2 MUST now run.
        log.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        runner
            .emit(ExtensionEvent::TurnStart {
                turn_index: 1,
                timestamp: 1,
            })
            .await
            .expect("second emit succeeds");
        assert_eq!(
            *log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec!["static-h1", "live-h2"]
        );

        // Removing live handlers via rollback_registration must immediately invalidate the cache.
        runtime.rollback_registration(checkpoint);
        assert_eq!(
            runner.has_handlers(EventKind::TurnStart),
            base_has_handlers(&runner, EventKind::TurnStart)
        );
        log.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        runner
            .emit(ExtensionEvent::TurnStart {
                turn_index: 2,
                timestamp: 2,
            })
            .await
            .expect("post-rollback emit succeeds");
        assert_eq!(
            *log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec!["static-h1"]
        );

        // Post-init Arc::make_mut mutation on runner.extensions must fall back cleanly.
        Arc::make_mut(&mut runner.extensions).clear();
        assert!(!runner.has_handlers(EventKind::TurnStart));
        assert!(runner.handlers(EventKind::TurnStart).is_empty());
        assert!(
            runner
                .create_context_for_extension(None)
                .expect("ctx")
                .loaded_extension_paths
                .is_empty()
        );
    }

    #[tokio::test]
    async fn invariant_context_values_changing_between_handlers_match_base() {
        let actions = Arc::new(MutableTestActions::default());
        let runtime = ExtensionRuntime::default();
        let observed = Arc::new(Mutex::new(Vec::<(
            Option<ThinkingLevel>,
            Option<ServiceTier>,
            usize,
        )>::new()));

        let mut ext_a = make_test_extension("/ext/a.ts", "local");
        let actions_a = Arc::clone(&actions);
        let rt_a = runtime.clone();
        let obs_a = Arc::clone(&observed);
        ext_a
            .handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(move |_event, ctx| {
                let actions = Arc::clone(&actions_a);
                let rt = rt_a.clone();
                let obs = Arc::clone(&obs_a);
                let snapshot = (
                    ctx.thinking_level,
                    ctx.service_tier,
                    ctx.registered_mcp_servers.len(),
                );
                Box::pin(async move {
                    obs.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(snapshot);
                    *actions
                        .thinking_level
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(ThinkingLevel::High);
                    *actions
                        .service_tier
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(ServiceTier::Priority);
                    rt.mcp_registry().update_extension(
                        "/ext/a.ts",
                        vec![RegisteredMcpServerDeclaration {
                            name: "srv-1".into(),
                            extension_path: "/ext/a.ts".into(),
                            registration_cwd: "/tmp".into(),
                            config: McpServerDeclaration {
                                command: Some("echo".into()),
                                ..Default::default()
                            },
                        }],
                    );
                    Ok(EventResult::None)
                })
            }));

        let mut ext_b = make_test_extension("/ext/b.ts", "local");
        let obs_b = Arc::clone(&observed);
        ext_b
            .handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(move |_event, ctx| {
                let obs = Arc::clone(&obs_b);
                let snapshot = (
                    ctx.thinking_level,
                    ctx.service_tier,
                    ctx.registered_mcp_servers.len(),
                );
                Box::pin(async move {
                    obs.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(snapshot);
                    Ok(EventResult::None)
                })
            }));

        let mut runner = ExtensionRunner::new(
            vec![ext_a, ext_b],
            runtime.clone(),
            EventBus::default(),
            bench_context(),
        );
        runner
            .bind_context_actions(Arc::clone(&actions) as Arc<dyn ExtensionContextActions>)
            .expect("bind actions");

        runner
            .emit(ExtensionEvent::TurnStart {
                turn_index: 0,
                timestamp: 0,
            })
            .await
            .expect("emit succeeds");

        let snapshots = observed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            snapshots,
            vec![
                (Some(ThinkingLevel::Low), Some(ServiceTier::Flex), 0),
                (Some(ThinkingLevel::High), Some(ServiceTier::Priority), 1),
            ],
            "handler 2 must observe fresh thinking_level, service_tier, and MCP registrations"
        );

        // If handler 1 invalidates the runtime, handler 2 must NOT run and emit must return Err
        // (proving create_context_for_extension runs fresh before handler 2, matching base).
        let h2_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runtime2 = ExtensionRuntime::default();
        let rt_inval = runtime2.clone();
        let mut ext_c = make_test_extension("/ext/c.ts", "local");
        ext_c
            .handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(move |_event, _ctx| {
                let rt_inval = rt_inval.clone();
                Box::pin(async move {
                    rt_inval.invalidate("runtime invalidated mid-dispatch");
                    Ok(EventResult::None)
                })
            }));
        let mut ext_d = make_test_extension("/ext/d.ts", "local");
        let h2_flag = Arc::clone(&h2_ran);
        ext_d
            .handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(move |_event, _ctx| {
                let h2_flag = Arc::clone(&h2_flag);
                Box::pin(async move {
                    h2_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(EventResult::None)
                })
            }));
        let mut runner2 = ExtensionRunner::new(
            vec![ext_c, ext_d],
            runtime2,
            EventBus::default(),
            bench_context(),
        );
        let err = runner2
            .emit(ExtensionEvent::TurnStart {
                turn_index: 0,
                timestamp: 0,
            })
            .await
            .err()
            .expect("invalidated runtime must stop dispatch before handler 2");
        assert!(err.message.contains("runtime invalidated mid-dispatch"));
        assert!(!h2_ran.load(std::sync::atomic::Ordering::SeqCst));

        // emit_before_provider_request_with_metadata when all handlers match exclude_path must
        // skip create_context_for_extension (matching base).
        let mut ext_p = make_test_extension("/ext/p.ts", "local");
        ext_p
            .handlers
            .entry(EventKind::BeforeProviderRequest)
            .or_default()
            .push(Arc::new(|_event, _ctx| {
                Box::pin(async { Ok(EventResult::None) })
            }));
        let mut runner3 = ExtensionRunner::new(
            vec![ext_p],
            ExtensionRuntime::default(),
            EventBus::default(),
            bench_context(),
        );
        let actions_p = Arc::new(MutableTestActions::default());
        runner3
            .bind_context_actions(Arc::clone(&actions_p) as Arc<dyn ExtensionContextActions>)
            .expect("bind actions");
        runner3
            .emit_before_provider_request_with_metadata(
                serde_json::json!({}),
                None,
                Some(BTreeMap::new()),
                Some("/ext/p.ts"),
            )
            .await
            .expect("excluded-only handler succeeds");
        assert_eq!(
            actions_p
                .service_tier_reads
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "excluded-only handler must not build context"
        );
    }

    #[tokio::test]
    async fn invariant_errors_and_panics_in_one_handler_match_base() {
        // Error in handler 1 must be reported while handler 2 still runs.
        let ran_h2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut ext_a = make_test_extension("/ext/err-a.ts", "local");
        ext_a
            .handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(|_event, _ctx| {
                Box::pin(async { Err(ExtensionFailure::new("handler-1 error")) })
            }));
        let mut ext_b = make_test_extension("/ext/err-b.ts", "local");
        let ran_h2_c = Arc::clone(&ran_h2);
        ext_b
            .handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(move |_event, _ctx| {
                let ran_h2 = Arc::clone(&ran_h2_c);
                Box::pin(async move {
                    ran_h2.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(EventResult::None)
                })
            }));

        let mut runner = ExtensionRunner::new(
            vec![ext_a, ext_b],
            ExtensionRuntime::default(),
            EventBus::default(),
            bench_context(),
        );
        runner
            .emit(ExtensionEvent::TurnStart {
                turn_index: 0,
                timestamp: 0,
            })
            .await
            .expect("handler error is isolated");
        assert!(ran_h2.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(runner.errors.len(), 1);
        assert_eq!(runner.errors[0].error, "handler-1 error");

        // Non-ExtensionFailure panic must unwind (not be swallowed), matching base.
        let mut ext_panic = make_test_extension("/ext/panic.ts", "local");
        ext_panic
            .handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(|_event, _ctx| {
                Box::pin(async {
                    panic!("unexpected bug panic");
                })
            }));
        let mut runner_panic = ExtensionRunner::new(
            vec![ext_panic],
            ExtensionRuntime::default(),
            EventBus::default(),
            bench_context(),
        );
        let join = tokio::spawn(async move {
            let _ = runner_panic
                .emit(ExtensionEvent::TurnStart {
                    turn_index: 0,
                    timestamp: 0,
                })
                .await;
        })
        .await;
        assert!(
            join.expect_err("non-ExtensionFailure panic must unwind")
                .is_panic()
        );
    }

    #[tokio::test]
    async fn invariant_cancellation_and_dropped_dispatch_match_base() {
        // 1. Signal aborted by handler 1 is visible to handler 2's fresh context.
        let actions = Arc::new(MutableTestActions::default());
        let h2_saw_aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut ext_a = make_test_extension("/ext/cancel-a.ts", "local");
        let actions_a = Arc::clone(&actions);
        ext_a
            .handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(move |_event, _ctx| {
                let actions = Arc::clone(&actions_a);
                Box::pin(async move {
                    let next_sig = AbortSignal::default();
                    next_sig.abort();
                    *actions
                        .signal
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(next_sig);
                    Ok(EventResult::None)
                })
            }));
        let mut ext_b = make_test_extension("/ext/cancel-b.ts", "local");
        let h2_flag = Arc::clone(&h2_saw_aborted);
        ext_b
            .handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(move |_event, ctx| {
                let h2_flag = Arc::clone(&h2_flag);
                let aborted = ctx.signal.as_ref().is_some_and(AbortSignal::is_aborted);
                Box::pin(async move {
                    h2_flag.store(aborted, std::sync::atomic::Ordering::SeqCst);
                    Ok(EventResult::None)
                })
            }));
        let mut runner = ExtensionRunner::new(
            vec![ext_a, ext_b],
            ExtensionRuntime::default(),
            EventBus::default(),
            bench_context(),
        );
        runner
            .bind_context_actions(Arc::clone(&actions) as Arc<dyn ExtensionContextActions>)
            .expect("bind actions");
        runner
            .emit(ExtensionEvent::TurnStart {
                turn_index: 0,
                timestamp: 0,
            })
            .await
            .expect("emit succeeds");
        assert!(h2_saw_aborted.load(std::sync::atomic::Ordering::SeqCst));

        // 2. Dropping an in-flight emit future mid-handler leaves DispatchIndex/LiveHandlerCache
        // clean and unpoisoned for subsequent dispatches.
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_h = Arc::clone(&entered);
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_h = Arc::clone(&hits);
        let mut ext_drop = make_test_extension("/ext/drop.ts", "local");
        ext_drop
            .handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(move |_event, _ctx| {
                let entered = Arc::clone(&entered_h);
                let hits = Arc::clone(&hits_h);
                Box::pin(async move {
                    let n = hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if n == 0 {
                        entered.notify_one();
                        std::future::pending::<()>().await;
                    }
                    Ok(EventResult::None)
                })
            }));
        let mut runner_drop = ExtensionRunner::new(
            vec![ext_drop],
            ExtensionRuntime::default(),
            EventBus::default(),
            bench_context(),
        );
        {
            let mut fut = Box::pin(runner_drop.emit(ExtensionEvent::TurnStart {
                turn_index: 0,
                timestamp: 0,
            }));
            tokio::select! {
                _ = &mut fut => panic!("first emit should stay pending"),
                () = entered.notified() => {}
            }
            // Drop `fut` mid-dispatch.
        }
        assert!(runner_drop.has_handlers(EventKind::TurnStart));
        runner_drop
            .emit(ExtensionEvent::TurnStart {
                turn_index: 1,
                timestamp: 1,
            })
            .await
            .expect("subsequent emit succeeds after cancelled dispatch");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn invariant_nested_dispatch_and_reentrant_live_registration_match_base() {
        let runtime = ExtensionRuntime::default();
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let nested_runner_slot: Arc<Mutex<Option<ExtensionRunner>>> = Arc::new(Mutex::new(None));

        let mut ext_outer = make_test_extension("/ext/outer.ts", "local");
        let slot_h1 = Arc::clone(&nested_runner_slot);
        let rt_h1 = runtime.clone();
        let log_h1 = Arc::clone(&log);
        ext_outer
            .handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(move |_event, _ctx| {
                let slot = Arc::clone(&slot_h1);
                let rt = rt_h1.clone();
                let log = Arc::clone(&log_h1);
                Box::pin(async move {
                    let outer_excl = PROVIDER_EXCLUDE_PATH.try_with(Clone::clone).ok().flatten();
                    log.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(format!("outer-h1:{outer_excl:?}"));
                    // Register a live handler before nested dispatch; nested dispatch must see it
                    // immediately without deadlocking on LiveHandlerCache.
                    let mut api = ExtensionApi::new(
                        make_test_extension("/ext/outer.ts", "local"),
                        ExtensionSessionProfile::default(),
                        EventBus::default(),
                        rt,
                    );
                    let log_live = Arc::clone(&log);
                    api.on(
                        EventKind::BeforeProviderRequest,
                        Arc::new(move |_event, _ctx| {
                            let log_live = Arc::clone(&log_live);
                            Box::pin(async move {
                                log_live
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .push("outer-excluded-should-not-run".into());
                                Ok(EventResult::None)
                            })
                        }),
                    );
                    let mut nested = slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                        .expect("nested runner initialized");
                    let _ = nested
                        .emit_before_provider_request_with_metadata(
                            serde_json::json!({}),
                            None,
                            Some(BTreeMap::new()),
                            outer_excl.as_deref(),
                        )
                        .await
                        .expect("nested dispatch succeeds");
                    let after_excl = PROVIDER_EXCLUDE_PATH.try_with(Clone::clone).ok().flatten();
                    assert_eq!(after_excl.as_deref(), Some("/ext/outer.ts"));
                    Ok(EventResult::None)
                })
            }));

        let mut ext_inner = make_test_extension("/ext/inner.ts", "local");
        let log_inner = Arc::clone(&log);
        ext_inner
            .handlers
            .entry(EventKind::BeforeProviderRequest)
            .or_default()
            .push(Arc::new(move |_event, _ctx| {
                let log = Arc::clone(&log_inner);
                Box::pin(async move {
                    let inner_excl = PROVIDER_EXCLUDE_PATH.try_with(Clone::clone).ok().flatten();
                    log.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(format!("inner-bpr:{inner_excl:?}"));
                    Ok(EventResult::None)
                })
            }));
        let log_h2 = Arc::clone(&log);
        ext_inner
            .handlers
            .entry(EventKind::TurnStart)
            .or_default()
            .push(Arc::new(move |_event, _ctx| {
                let log = Arc::clone(&log_h2);
                Box::pin(async move {
                    let outer2_excl = PROVIDER_EXCLUDE_PATH.try_with(Clone::clone).ok().flatten();
                    log.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(format!("outer-h2:{outer2_excl:?}"));
                    Ok(EventResult::None)
                })
            }));

        let mut runner = ExtensionRunner::new(
            vec![ext_outer, ext_inner],
            runtime,
            EventBus::default(),
            bench_context(),
        );
        *nested_runner_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(runner.clone());

        runner
            .emit(ExtensionEvent::TurnStart {
                turn_index: 0,
                timestamp: 0,
            })
            .await
            .expect("outer emit with nested dispatch succeeds");

        assert_eq!(
            *log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![
                "outer-h1:Some(\"/ext/outer.ts\")",
                "inner-bpr:Some(\"/ext/inner.ts\")",
                "outer-h2:Some(\"/ext/inner.ts\")",
            ]
        );
    }
}
