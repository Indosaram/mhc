//! Port of handoff-hint/index.ts.
use crate::brief::{HandoffBriefInput, build_handoff_brief};
use crate::estimate::{HandoffEstimate, estimate_handoff, hint_text};
use maho_ai::auth::types::CredentialType;
use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionContext, ExtensionEvent,
    ExtensionFailure, ExtensionMode, ExtensionWidgetAction, ExtensionWidgetOptions,
    InputEventResult, InputSource, Model, NewSessionOptions, NotificationType, SendMessageOptions,
    SessionEntry, SessionKind, SessionManager, ToolContent, WidgetContent, WidgetPlacement,
};
use maho_ext_goal::types::{Goal, GoalStatus};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::task::JoinHandle;

pub const HANDOFF_HINT_ENTRY_TYPE: &str = "handoff-hint";
pub const HANDOFF_BRIEF_MESSAGE_TYPE: &str = "handoff-brief";
pub const HANDOFF_HINT_EVENT: &str = "handoff_hint";
pub const HANDOFF_HINT_WIDGET_KEY: &str = "handoff-hint";
pub const HANDOFF_COMMAND: &str = "handoff";
pub const START_FRESH_LABEL: &str = "Start fresh with a handoff";
pub const KEEP_GOING_LABEL: &str = "Keep going";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HandoffHintSettings {
    pub enabled: bool,
    pub min_context_tokens: u64,
    pub min_saving_usd: f64,
}

pub const DEFAULT_HANDOFF_HINT_SETTINGS: HandoffHintSettings = HandoffHintSettings {
    enabled: true,
    min_context_tokens: 200_000,
    min_saving_usd: 1.0,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandoffHintAction {
    Shown,
    Accepted,
    Dismissed,
}

impl HandoffHintAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shown => "shown",
            Self::Accepted => "accepted",
            Self::Dismissed => "dismissed",
        }
    }
}

pub type SettingsReader = Arc<dyn Fn() -> HandoffHintSettings + Send + Sync>;
pub type GoalReader = Arc<dyn Fn(&ExtensionContext) -> Option<Goal> + Send + Sync>;
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// The extension. `settings` supplies `settings.handoffHint` (the host exposes no settings reader to
/// extensions yet), `read_goal` the session's goal, `now` the clock in Unix milliseconds.
pub struct HandoffHint {
    pub settings: SettingsReader,
    pub read_goal: GoalReader,
    pub now: Clock,
}

impl Default for HandoffHint {
    fn default() -> Self {
        Self {
            settings: Arc::new(|| DEFAULT_HANDOFF_HINT_SETTINGS),
            read_goal: Arc::new(|ctx| {
                let reference = maho_ext_goal::store_ref::context_goal_store_ref(ctx);
                maho_ext_goal::read_goal(&reference).ok().flatten()
            }),
            now: Arc::new(maho_ai::utils::diagnostics::now_ms),
        }
    }
}

pub fn prompt_tokens_of_first_reply(entries: &[SessionEntry]) -> Option<u64> {
    entries.iter().find_map(|entry| {
        if entry.data.get("type").and_then(Value::as_str) != Some("message") {
            return None;
        }
        let message = entry.data.get("message")?;
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            return None;
        }
        let usage = message.get("usage")?;
        let field = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
        let tokens = match usage.get("contextUsage") {
            Some(context) => context.get("input").and_then(Value::as_u64).unwrap_or(0),
            None => field("input") + field("cacheRead") + field("cacheWrite"),
        };
        (tokens > 0).then_some(tokens)
    })
}

/// `prompt_tokens_of_first_reply` of the branch ending at `leaf`, whose newest compaction was
/// `compaction`.
#[derive(Clone, Debug, PartialEq)]
struct FirstReply {
    leaf: Option<String>,
    compaction: Option<String>,
    tokens: Option<u64>,
}

// PERF-DIVERGENCE(handoff-hint/index.ts): upstream reads the whole branch on every idle-TTL check
// to find the first reply; this port remembers the answer. A found first reply stays first while
// the session only appends, so it is kept until a new compaction (its mirror trim drops the start
// of the resident branch) or an event that moves the branch (`forget_first_reply_on`); a branch
// without one is read again once its leaf moves.
fn first_reply_tokens(memo: &mut Option<FirstReply>, session: &dyn SessionManager) -> Option<u64> {
    let compaction = session
        .get_latest_branch_entry_of_kind("compaction")
        .map(|entry| entry.id);
    let leaf = session.get_leaf_id();
    if let Some(known) = memo.as_ref().filter(|known| {
        known.compaction == compaction && (known.tokens.is_some() || known.leaf == leaf)
    }) {
        return known.tokens;
    }
    let tokens = prompt_tokens_of_first_reply(&session.get_branch());
    *memo = Some(FirstReply {
        leaf,
        compaction,
        tokens,
    });
    tokens
}

pub fn last_reply_at_ms(entries: &[SessionEntry]) -> Option<i64> {
    entries.iter().rev().find_map(|entry| {
        if entry.data.get("type").and_then(Value::as_str) != Some("message") {
            return None;
        }
        let message = entry.data.get("message")?;
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            return None;
        }
        message.get("timestamp").and_then(Value::as_i64)
    })
}

pub fn was_dismissed(entries: &[SessionEntry]) -> bool {
    entries.iter().any(|entry| {
        entry.data.get("type").and_then(Value::as_str) == Some("custom")
            && entry.data.get("customType").and_then(Value::as_str) == Some(HANDOFF_HINT_ENTRY_TYPE)
            && entry
                .data
                .get("data")
                .and_then(|data| data.get("phase"))
                .and_then(Value::as_str)
                == Some("dismissed")
    })
}

#[derive(Default)]
struct State {
    ctx: Option<ExtensionContext>,
    timer: Option<JoinHandle<()>>,
    last_request_at_ms: Option<i64>,
    human_started_turn: bool,
    dismissed: bool,
    shown_this_crossing: bool,
    visible: Option<HandoffEstimate>,
    first_reply: Option<FirstReply>,
}

impl State {
    /// Drops the remembered first reply on events after which the branch may start differently:
    /// another session (start, resume, fork, reload), a tree move, or a compaction. A compaction
    /// appended without an event (the model-switch reduction) is caught by `first_reply_tokens`.
    fn forget_first_reply_on(&mut self, event: &ExtensionEvent) {
        if matches!(
            event,
            ExtensionEvent::SessionStart(_)
                | ExtensionEvent::SessionTree { .. }
                | ExtensionEvent::SessionCompact(_)
        ) {
            self.first_reply = None;
        }
    }
}

struct Shared {
    deps: HandoffHint,
    worker: bool,
    sender: ExtensionApi,
    state: Mutex<State>,
    ping: Mutex<Option<maho_ext_api::BusSubscription>>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn is_subscription(ctx: &ExtensionContext, model: &Model) -> bool {
    matches!(
        ctx.model_registry
            .get_stored_credential_type(&model.provider),
        Ok(Some(CredentialType::OAuth))
    )
}

fn hint_event(
    action: HandoffHintAction,
    ctx: &ExtensionContext,
    estimate: &HandoffEstimate,
) -> Value {
    let model = ctx.model.as_ref();
    json!({
        "action": action.as_str(),
        "sessionId": ctx.session_manager.session_id(),
        "provider": model.map_or("", |model| model.provider.as_str()),
        "model": model.map_or("", |model| model.id.as_str()),
        "contextTokens": estimate.context_tokens,
        "nextReplyUsd": estimate.next_reply_usd,
        "freshUsd": estimate.fresh_usd,
        "savingUsd": estimate.saving_usd,
        "subscription": model.is_some_and(|model| is_subscription(ctx, model)),
    })
}

impl Shared {
    fn emit(&self, action: HandoffHintAction, ctx: &ExtensionContext, estimate: &HandoffEstimate) {
        self.sender
            .events
            .emit(HANDOFF_HINT_EVENT, &hint_event(action, ctx, estimate));
    }

    fn render(&self, ctx: &ExtensionContext, estimate: &HandoffEstimate) {
        let subscription = ctx
            .model
            .as_ref()
            .is_some_and(|model| is_subscription(ctx, model));
        lock(&self.state).visible = Some(estimate.clone());
        ctx.ui.set_widget(
            HANDOFF_HINT_WIDGET_KEY,
            Some(WidgetContent::Lines(vec![hint_text(
                estimate,
                subscription,
            )])),
            ExtensionWidgetOptions {
                placement: WidgetPlacement::AboveEditor,
                actions: Some(vec![
                    ExtensionWidgetAction {
                        label: START_FRESH_LABEL.to_owned(),
                        command: format!("/{HANDOFF_COMMAND}"),
                    },
                    ExtensionWidgetAction {
                        label: KEEP_GOING_LABEL.to_owned(),
                        command: format!("/{HANDOFF_COMMAND} keep"),
                    },
                ]),
            },
        );
    }

    fn disarm(&self) {
        if let Some(timer) = lock(&self.state).timer.take() {
            timer.abort();
        }
    }

    fn hide(&self, ctx: Option<&ExtensionContext>) {
        if lock(&self.state).visible.take().is_none() {
            return;
        }
        if let Some(ctx) = ctx {
            ctx.ui.set_widget(
                HANDOFF_HINT_WIDGET_KEY,
                None,
                ExtensionWidgetOptions::default(),
            );
        }
    }

    fn eligible_estimate(
        &self,
        state: &mut State,
        ctx: &ExtensionContext,
    ) -> Option<HandoffEstimate> {
        let settings = (self.deps.settings)();
        let model = ctx.model.as_ref()?;
        if !settings.enabled || state.dismissed || self.worker || !state.human_started_turn {
            return None;
        }
        if !matches!(ctx.mode, ExtensionMode::Tui | ExtensionMode::Rpc) {
            return None;
        }
        if !ctx.has_ui || !ctx.is_idle() || ctx.has_pending_messages().ok()? || ctx.is_compacting()
        {
            return None;
        }
        let usage = ctx.get_context_usage().ok()??;
        let tokens = usage.tokens?;
        if tokens < settings.min_context_tokens {
            state.shown_this_crossing = false;
            return None;
        }
        if state.shown_this_crossing {
            return None;
        }
        if usage.context_window > 0
            && tokens as f64
                >= usage.context_window as f64
                    * maho_ext_compaction::policy::base_threshold_ratio_for_window(
                        usage.context_window as f64,
                    )
        {
            return None;
        }
        if (self.deps.read_goal)(ctx).is_some_and(|goal| goal.status == GoalStatus::Active) {
            return None;
        }
        let fresh = first_reply_tokens(&mut state.first_reply, ctx.session_manager.as_ref())
            .unwrap_or(tokens);
        let estimate = estimate_handoff(model, tokens, fresh, (self.deps.now)())?;
        (estimate.saving_usd >= settings.min_saving_usd).then_some(estimate)
    }

    fn show_if_due(&self) {
        let (ctx, estimate) = {
            let mut state = lock(&self.state);
            state.timer = None;
            let Some(ctx) = state.ctx.clone() else {
                return;
            };
            if state.visible.is_some() {
                return;
            }
            let Some(estimate) = self.eligible_estimate(&mut state, &ctx) else {
                return;
            };
            if !ctx.is_idle() {
                return;
            }
            state.shown_this_crossing = true;
            (ctx, estimate)
        };
        self.render(&ctx, &estimate);
        self.emit(HandoffHintAction::Shown, &ctx, &estimate);
    }
}

fn arm(shared: &Arc<Shared>) {
    shared.disarm();
    let delay_ms = {
        let state = lock(&shared.state);
        let (Some(ctx), Some(last)) = (state.ctx.as_ref(), state.last_request_at_ms) else {
            return;
        };
        let Some(model) = ctx.model.as_ref() else {
            return;
        };
        if state.dismissed || shared.worker || !(shared.deps.settings)().enabled {
            return;
        }
        let Some(ttl_seconds) =
            maho_ai::utils::prompt_cache_ttl::resolve_prompt_cache_ttl_seconds(model, None)
        else {
            return;
        };
        (last + ttl_seconds as i64 * 1000 - (shared.deps.now)()).max(0) as u64
    };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let task = Arc::clone(shared);
    let handle = runtime.spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        task.show_if_due();
    });
    lock(&shared.state).timer = Some(handle);
}

fn unknown_argument(argument: &str) -> String {
    format!(
        "Unknown /{HANDOFF_COMMAND} argument \"{argument}\". Use /{HANDOFF_COMMAND} to start fresh or /{HANDOFF_COMMAND} keep to keep going."
    )
}

async fn start_fresh(
    shared: &Arc<Shared>,
    ctx: &maho_ext_api::ExtensionCommandContext,
) -> Result<(), ExtensionFailure> {
    let estimate = lock(&shared.state).visible.clone();
    let usage = ctx.get_context_usage()?;
    let goal = (shared.deps.read_goal)(ctx);
    let model_label = ctx
        .model
        .as_ref()
        .map(|model| format!("{}/{}", model.provider, model.id));
    let session_file = ctx
        .session_manager
        .session_file()
        .map(|path| path.to_string_lossy().into_owned());
    let entries = ctx.session_manager.get_branch();
    let cwd = ctx.cwd.to_string_lossy().into_owned();
    let brief = build_handoff_brief(&HandoffBriefInput {
        entries: &entries,
        goal: goal.as_ref(),
        cwd: &cwd,
        model_label: model_label.as_deref(),
        previous_session_file: session_file.as_deref(),
        context_tokens: usage
            .and_then(|usage| usage.tokens)
            .or_else(|| estimate.as_ref().map(|estimate| estimate.context_tokens))
            .unwrap_or(0),
    });
    let accepted = estimate
        .as_ref()
        .map(|estimate| hint_event(HandoffHintAction::Accepted, ctx, estimate));
    let session_id = ctx.session_manager.session_id().to_owned();
    shared.hide(Some(&ctx.context));
    let brief = Arc::new(brief);
    let result = ctx
        .new_session(NewSessionOptions {
            parent_session: session_file,
            setup: None,
            with_session: Some(Arc::new(move |next| {
                let brief = Arc::clone(&brief);
                Box::pin(async move {
                    next.send_message(
                        maho_ext_api::CustomMessage {
                            custom_type: HANDOFF_BRIEF_MESSAGE_TYPE.into(),
                            content: vec![ToolContent::text(brief.as_str())],
                            display: true,
                            details: None,
                        },
                        SendMessageOptions {
                            trigger_turn: false,
                            deliver_as: None,
                        },
                    )
                    .await
                })
            })),
        })
        .await?;
    if result.cancelled {
        if let Some(estimate) = estimate
            && ctx.session_manager.session_id() == session_id
        {
            shared.render(ctx, &estimate);
        }
        return Ok(());
    }
    if let Some(accepted) = accepted {
        shared.sender.events.emit(HANDOFF_HINT_EVENT, &accepted);
    }
    Ok(())
}

impl Extension for HandoffHint {
    fn register(&self, api: &mut ExtensionApi) {
        let shared = Arc::new(Shared {
            deps: HandoffHint {
                settings: Arc::clone(&self.settings),
                read_goal: Arc::clone(&self.read_goal),
                now: Arc::clone(&self.now),
            },
            worker: api.profile.session_kind == SessionKind::Worker,
            sender: ExtensionApi::new(
                api.registered.clone(),
                api.profile.clone(),
                api.events.clone(),
                api.runtime.clone(),
            ),
            state: Mutex::new(State::default()),
            ping: Mutex::new(None),
        });

        let command_shared = Arc::clone(&shared);
        api.register_command_with_context(
            HANDOFF_COMMAND,
            Some(
                "Start a fresh session seeded with a short handoff brief (`/handoff keep` hides the hint)"
                    .into(),
            ),
            Some("[keep]".into()),
            Arc::new(move |args, ctx| {
                let shared = Arc::clone(&command_shared);
                Box::pin(async move {
                    let argument = args.trim();
                    if !argument.is_empty() && argument != "keep" {
                        ctx.ui
                            .notify(&unknown_argument(argument), NotificationType::Warning);
                        return Ok(());
                    }
                    if argument == "keep" {
                        let estimate = {
                            let mut state = lock(&shared.state);
                            state.dismissed = true;
                            state.visible.clone()
                        };
                        shared.disarm();
                        shared.hide(Some(&ctx.context));
                        shared
                            .sender
                            .append_entry(HANDOFF_HINT_ENTRY_TYPE, Some(json!({"phase": "dismissed"})))?;
                        if let Some(estimate) = estimate {
                            shared.emit(HandoffHintAction::Dismissed, ctx, &estimate);
                        }
                        return Ok(());
                    }
                    start_fresh(&shared, ctx).await
                })
            }),
        );

        for kind in [
            EventKind::SessionStart,
            EventKind::Input,
            EventKind::AgentStart,
            EventKind::AgentEnd,
            EventKind::AgentSettled,
            EventKind::SessionCompact,
            EventKind::SessionTree,
            EventKind::ModelSelect,
            EventKind::SessionShutdown,
        ] {
            let shared = Arc::clone(&shared);
            api.on(
                kind,
                Arc::new(move |event, ctx| {
                    let shared = Arc::clone(&shared);
                    let mut result = EventResult::None;
                    lock(&shared.state).forget_first_reply_on(event);
                    match event {
                        ExtensionEvent::SessionStart(_) => {
                            shared.disarm();
                            let mut dismissed = false;
                            let mut last_reply_ms: Option<i64> = None;
                            ctx.session_manager
                                .visit_branch_unmaterialized(&mut |data| match data
                                    .get("type")
                                    .and_then(Value::as_str)
                                {
                                    Some("custom")
                                        if !dismissed
                                            && data.get("customType").and_then(Value::as_str)
                                                == Some(HANDOFF_HINT_ENTRY_TYPE)
                                            && data
                                                .get("data")
                                                .and_then(|inner| inner.get("phase"))
                                                .and_then(Value::as_str)
                                                == Some("dismissed") =>
                                    {
                                        dismissed = true;
                                    }
                                    Some("message") => {
                                        if let Some(message) = data.get("message")
                                            && message.get("role").and_then(Value::as_str)
                                                == Some("assistant")
                                            && let Some(ts) =
                                                message.get("timestamp").and_then(Value::as_i64)
                                        {
                                            last_reply_ms = Some(ts);
                                        }
                                    }
                                    _ => {}
                                });
                            {
                                let mut state = lock(&shared.state);
                                state.ctx = Some(ctx.clone());
                                state.visible = None;
                                state.shown_this_crossing = false;
                                state.dismissed = dismissed;
                                // A session opened with history belongs to whoever opened it, and its
                                // cache aged from the last reply: arm from there.
                                state.last_request_at_ms = last_reply_ms;
                                state.human_started_turn = state.last_request_at_ms.is_some();
                            }
                            arm(&shared);
                        }
                        ExtensionEvent::Input(input) => {
                            lock(&shared.state).human_started_turn =
                                input.source != InputSource::Extension;
                            shared.disarm();
                            let current = lock(&shared.state).ctx.clone();
                            shared.hide(current.as_ref());
                            result = EventResult::Input(InputEventResult::Continue);
                        }
                        ExtensionEvent::AgentStart => {
                            shared.disarm();
                            let current = lock(&shared.state).ctx.clone();
                            shared.hide(current.as_ref());
                        }
                        ExtensionEvent::AgentEnd { .. } => {
                            let mut state = lock(&shared.state);
                            state.ctx = Some(ctx.clone());
                            state.last_request_at_ms = Some((shared.deps.now)());
                        }
                        ExtensionEvent::AgentSettled { .. } => {
                            lock(&shared.state).ctx = Some(ctx.clone());
                            arm(&shared);
                        }
                        ExtensionEvent::SessionCompact(_) => {
                            let current = lock(&shared.state).ctx.clone();
                            shared.hide(current.as_ref());
                            arm(&shared);
                        }
                        ExtensionEvent::ModelSelect(selected) => {
                            let mut next = ctx.clone();
                            next.model = Some(selected.model.clone());
                            lock(&shared.state).ctx = Some(next);
                            arm(&shared);
                        }
                        ExtensionEvent::SessionShutdown(_) => {
                            shared.disarm();
                            lock(&shared.state).ctx = None;
                        }
                        _ => {}
                    }
                    Box::pin(async move { Ok(result) })
                }),
            );
        }

        let ping_shared = Arc::downgrade(&shared);
        let subscription = api.events.on(
            maho_ext_cache_keepalive::CACHE_WARM_PING_EVENT,
            Arc::new(move |_| {
                let Some(shared) = ping_shared.upgrade() else {
                    return;
                };
                let armed = {
                    let mut state = lock(&shared.state);
                    state.last_request_at_ms = Some((shared.deps.now)());
                    state.timer.is_some()
                };
                if armed {
                    arm(&shared);
                }
            }),
        );
        *shared.ping.lock().unwrap_or_else(PoisonError::into_inner) = Some(subscription);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(data: Value) -> SessionEntry {
        SessionEntry {
            id: "e".into(),
            parent_id: None,
            timestamp: String::new(),
            kind: String::new(),
            data,
        }
    }

    fn assistant(timestamp: i64, input: u64, cache_read: u64, cache_write: u64) -> SessionEntry {
        entry(json!({"type": "message", "message": {
            "role": "assistant", "timestamp": timestamp,
            "usage": {"input": input, "cacheRead": cache_read, "cacheWrite": cache_write}
        }}))
    }

    #[test]
    fn first_reply_prompt_tokens_skip_empty_usage() {
        let entries = [
            assistant(1, 0, 0, 0),
            assistant(2, 10, 20, 30),
            assistant(3, 99, 0, 0),
        ];
        assert_eq!(prompt_tokens_of_first_reply(&entries), Some(60));
        assert_eq!(prompt_tokens_of_first_reply(&[]), None);
    }

    #[test]
    fn first_reply_prompt_tokens_prefer_context_usage_over_billed_tokens() {
        let mut reply = assistant(1, 10, 20, 30);
        reply.data["message"]["usage"]["contextUsage"] = json!({"input": 90});
        assert_eq!(prompt_tokens_of_first_reply(&[reply]), Some(90));
    }

    #[test]
    fn first_reply_prompt_tokens_skip_explicitly_unknown_context_usage() {
        let mut reply = assistant(1, 10, 20, 30);
        reply.data["message"]["usage"]["contextUsage"] = Value::Null;
        assert_eq!(
            prompt_tokens_of_first_reply(&[reply, assistant(2, 40, 0, 0)]),
            Some(40)
        );
    }

    /// A branch whose leaf is the id of its newest entry, counting `get_branch` reads.
    #[derive(Default)]
    struct CountingBranch {
        entries: Mutex<Vec<SessionEntry>>,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl CountingBranch {
        fn push(&self, id: &str, mut entry: SessionEntry) {
            entry.id = id.into();
            self.entries.lock().expect("entries").push(entry);
        }

        fn reads(&self) -> usize {
            self.reads.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn uncached(&self) -> Option<u64> {
            prompt_tokens_of_first_reply(&self.entries.lock().expect("entries"))
        }
    }

    impl maho_ext_api::ToolSessionManager for CountingBranch {
        fn session_id(&self) -> &str {
            "s"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            None
        }
    }

    impl SessionManager for CountingBranch {
        fn get_entries(&self) -> Vec<SessionEntry> {
            self.entries.lock().expect("entries").clone()
        }
        fn get_branch(&self) -> Vec<SessionEntry> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.get_entries()
        }
        fn get_leaf_id(&self) -> Option<String> {
            self.entries
                .lock()
                .expect("entries")
                .last()
                .map(|entry| entry.id.clone())
        }
        fn get_latest_branch_entry_of_kind(&self, kind: &str) -> Option<SessionEntry> {
            self.entries
                .lock()
                .expect("entries")
                .iter()
                .rev()
                .find(|entry| entry.kind == kind)
                .cloned()
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }

    fn user(timestamp: i64) -> SessionEntry {
        entry(json!({"type": "message", "message": {"role": "user", "timestamp": timestamp}}))
    }

    #[test]
    fn first_reply_is_read_once_until_the_branch_may_start_differently() {
        let branch = CountingBranch::default();
        branch.push("u1", user(1));
        branch.push("a1", assistant(2, 10, 20, 30));
        let mut state = State::default();

        let first = first_reply_tokens(&mut state.first_reply, &branch);
        branch.push("u2", user(3));
        branch.push("a2", assistant(4, 99, 0, 0));
        let second = first_reply_tokens(&mut state.first_reply, &branch);
        assert_eq!((first, second), (Some(60), Some(60)));
        assert_eq!(second, branch.uncached());
        assert_eq!(branch.reads(), 1);

        state.forget_first_reply_on(&ExtensionEvent::AgentSettled {
            fallback_exhausted: None,
        });
        assert_eq!(
            first_reply_tokens(&mut state.first_reply, &branch),
            Some(60)
        );
        assert_eq!(branch.reads(), 1);

        // A tree move to another branch: the first reply differs and is read again.
        *branch.entries.lock().expect("entries") = vec![user(1)];
        branch.push("b1", assistant(5, 7, 0, 0));
        state.forget_first_reply_on(&ExtensionEvent::SessionTree {
            new_leaf_id: Some("b1".into()),
            old_leaf_id: Some("a2".into()),
            summary_entry: None,
            from_extension: None,
        });
        let moved = first_reply_tokens(&mut state.first_reply, &branch);
        assert_eq!(moved, Some(7));
        assert_eq!(moved, branch.uncached());
        assert_eq!(branch.reads(), 2);

        // A compaction event drops the value even when the branch reads the same.
        state.forget_first_reply_on(&ExtensionEvent::SessionCompact(
            maho_ext_api::SessionCompactEvent::Accepted {
                reason: maho_ext_api::CompactionReason::Threshold,
                request_id: "r".into(),
                compaction_entry: entry(json!({"type": "compaction"})),
                from_extension: false,
                will_retry: false,
            },
        ));
        assert_eq!(first_reply_tokens(&mut state.first_reply, &branch), Some(7));
        assert_eq!(branch.reads(), 3);

        // A compaction appended without an event (the model-switch reduction) trims the resident
        // branch past the first reply.
        let mut compaction = entry(json!({"type": "compaction"}));
        compaction.kind = "compaction".into();
        *branch.entries.lock().expect("entries") = Vec::new();
        branch.push("k", compaction);
        branch.push("c", assistant(6, 0, 5, 0));
        let compacted = first_reply_tokens(&mut state.first_reply, &branch);
        assert_eq!(compacted, Some(5));
        assert_eq!(compacted, branch.uncached());
        assert_eq!(branch.reads(), 4);
        branch.push("a3", assistant(7, 50, 0, 0));
        assert_eq!(first_reply_tokens(&mut state.first_reply, &branch), Some(5));
        assert_eq!(branch.reads(), 4);
    }

    #[test]
    fn a_branch_without_a_first_reply_is_reread_only_after_its_leaf_moves() {
        let branch = CountingBranch::default();
        branch.push("u1", user(1));
        branch.push("a0", assistant(2, 0, 0, 0));
        let mut first_reply = None;

        assert_eq!(first_reply_tokens(&mut first_reply, &branch), None);
        assert_eq!(first_reply_tokens(&mut first_reply, &branch), None);
        assert_eq!(branch.reads(), 1);

        branch.push("a1", assistant(3, 40, 0, 0));
        let appended = first_reply_tokens(&mut first_reply, &branch);
        assert_eq!(appended, Some(40));
        assert_eq!(appended, branch.uncached());
        assert_eq!(branch.reads(), 2);
    }

    #[test]
    fn last_reply_timestamp_is_the_newest_assistant_message() {
        let entries = [
            assistant(5, 1, 0, 0),
            entry(json!({"type": "message", "message": {"role": "user", "timestamp": 9}})),
            assistant(7, 1, 0, 0),
            entry(json!({"type": "message", "message": {"role": "user", "timestamp": 11}})),
        ];
        assert_eq!(last_reply_at_ms(&entries), Some(7));
    }

    #[test]
    fn dismissal_is_read_from_custom_entries() {
        let dismissed = entry(json!({
            "type": "custom", "customType": HANDOFF_HINT_ENTRY_TYPE, "data": {"phase": "dismissed"}
        }));
        let other =
            entry(json!({"type": "custom", "customType": "x", "data": {"phase": "dismissed"}}));
        assert!(was_dismissed(&[other.clone(), dismissed]));
        assert!(!was_dismissed(&[other]));
    }

    #[test]
    fn unknown_argument_message_matches_upstream() {
        assert_eq!(
            unknown_argument("later"),
            "Unknown /handoff argument \"later\". Use /handoff to start fresh or /handoff keep to keep going."
        );
    }
}
