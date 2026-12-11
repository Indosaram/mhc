//! Running a Claude command: argument substitution, the one-turn model override and routing
//! through the `task` tool (`docs/cleanroom/specs/claude-code-compat.md` §2.3, §3, §4, §6.2).

use super::discovery::ClaudeCommand;
use maho_ai::utils::abort::AbortSignal;
use maho_core::prompt_templates::{parse_command_args, substitute_args};
use maho_ext_api::NotificationType;
use maho_ext_hooks::claude_plugins::PLUGIN_ROOT_PLACEHOLDER;
use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

/// Custom message type of a routed command's result (interface fact).
pub const RESULT_MESSAGE_TYPE: &str = "claude_command_result";
/// The tool routed commands call.
pub const TASK_TOOL: &str = "task";

pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What a routed `task` call returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskOutcome {
    pub text: String,
    pub is_error: bool,
}

/// The session effects a command needs; the extension implements it over the extension API.
pub trait CommandHost: Send + Sync {
    fn notify(&self, message: &str, kind: NotificationType);
    /// `provider/id` of every model with usable credentials.
    fn available_models(&self) -> Vec<String>;
    /// `provider/id` of the session's current model.
    fn current_model(&self) -> Option<String>;
    fn has_task_tool(&self) -> bool;
    fn send_user_message(&self, text: String) -> Result<(), String>;
    fn send_result(&self, text: String, details: Value) -> Result<(), String>;
    fn run_task(
        &self,
        params: Value,
        signal: AbortSignal,
    ) -> HostFuture<'_, Result<TaskOutcome, String>>;
    /// Switches this session to `provider/id` without saving it as the default model; `Ok(false)`
    /// when the session refused it.
    fn switch_model<'a>(&'a self, model: &'a str) -> HostFuture<'a, Result<bool, String>>;
    fn wait_for_idle(&self) -> HostFuture<'_, ()>;
}

/// The model a command's `model` key asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelChoice {
    /// No key, a blank or non-string value, or `inherit`.
    Inherit,
    /// Canonical `provider/id`.
    Resolved(String),
    /// A value no available model serves.
    Unresolved(String),
}

/// Resolves a `model` front matter value against the available models: exact `provider/id`,
/// then the availability matcher delegated tasks use (aliases such as `sonnet`, fuzzy ids).
pub fn resolve_model(value: Option<&Value>, available: &[String]) -> ModelChoice {
    let Some(reference) = value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    else {
        return ModelChoice::Inherit;
    };
    if reference.eq_ignore_ascii_case("inherit") {
        return ModelChoice::Inherit;
    }
    if available.iter().any(|model| model == reference) {
        return ModelChoice::Resolved(reference.to_owned());
    }
    let providers = maho_model_select::grammar::provider_of(reference).map(|p| vec![p.to_owned()]);
    match maho_model_select::match_available(reference, available, providers.as_deref()) {
        Some(model) => ModelChoice::Resolved(model),
        None => ModelChoice::Unresolved(reference.to_owned()),
    }
}

/// The message or task text for `command` run with `args` (the rest of the command line).
pub fn expand(command: &ClaudeCommand, args: &str) -> String {
    let body = match &command.plugin_root {
        Some(root) => command
            .body
            .replace(PLUGIN_ROOT_PLACEHOLDER, &root.to_string_lossy()),
        None => command.body.clone(),
    };
    let request = args.trim();
    if let Some(dir) = &command.skill_dir {
        let mut text = format!(
            "Skill directory: {} (relative paths in this skill resolve against it)\n\n{body}",
            dir.display()
        );
        if !request.is_empty() {
            text.push_str(&format!("\n\nUser request:\n{request}"));
        }
        return text;
    }
    // Any placeholder changes the text when substituted with no arguments at all.
    if substitute_args(&body, &[]) != body {
        return substitute_args(&body, &parse_command_args(args));
    }
    if request.is_empty() {
        body
    } else {
        format!("{body}\n\nUser request:\n{request}")
    }
}

/// The `task` tool parameters for a routed command.
pub fn task_params(text: &str, agent: Option<&str>, model: Option<&str>) -> Value {
    let mut params = json!({ "task": text });
    if let Some(agent) = agent {
        params["agent"] = json!(agent);
    }
    if let Some(model) = model {
        params["model"] = json!(model);
    }
    params
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingRevert {
    previous: String,
    applied: String,
}

/// The model to restore when the turn a command started settles.
#[derive(Debug, Default)]
pub struct ModelOverrides {
    pending: Mutex<Option<PendingRevert>>,
}

impl ModelOverrides {
    fn set(&self, pending: Option<PendingRevert>) {
        *self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = pending;
    }

    fn take(&self) -> Option<PendingRevert> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// The turn settled (done, aborted or failed): switch back unless the user picked another
    /// model meanwhile.
    pub async fn settle(&self, host: &dyn CommandHost) {
        let Some(pending) = self.take() else {
            return;
        };
        if host.current_model().as_deref() != Some(pending.applied.as_str()) {
            return;
        }
        match host.switch_model(&pending.previous).await {
            Ok(true) => {}
            Ok(false) => host.notify(
                &format!("Could not switch back to {}", pending.previous),
                NotificationType::Warning,
            ),
            Err(reason) => host.notify(
                &format!("Could not switch back to {}: {reason}", pending.previous),
                NotificationType::Warning,
            ),
        }
    }
}

/// Runs `command` with `args`. `signal` aborts a routed command's task.
pub async fn run_command(
    host: &dyn CommandHost,
    overrides: &ModelOverrides,
    command: &ClaudeCommand,
    args: &str,
    signal: AbortSignal,
) {
    let name = &command.name;
    if !command.file.exists() {
        host.notify(
            &format!(
                "/{name} no longer exists ({} was removed); run /reload to refresh the command list",
                command.file.display()
            ),
            NotificationType::Warning,
        );
        return;
    }
    let text = expand(command, args);
    let model = match resolve_model(command.model.as_ref(), &host.available_models()) {
        ModelChoice::Resolved(model) => Some(model),
        ModelChoice::Inherit => None,
        ModelChoice::Unresolved(value) => {
            host.notify(
                &format!("/{name}: model \"{value}\" is not available; using the current model"),
                NotificationType::Warning,
            );
            None
        }
    };
    if command.routed() {
        run_routed(host, command, &text, model.as_deref(), signal).await;
    } else {
        run_direct(host, overrides, name, text, model).await;
    }
}

async fn run_routed(
    host: &dyn CommandHost,
    command: &ClaudeCommand,
    text: &str,
    model: Option<&str>,
    signal: AbortSignal,
) {
    let name = &command.name;
    if !host.has_task_tool() {
        host.notify(
            &format!("/{name} could not run: the task tool is not available in this session"),
            NotificationType::Error,
        );
        return;
    }
    let params = task_params(text, command.agent.as_deref(), model);
    let outcome = host.run_task(params, signal.clone()).await;
    if signal.aborted() {
        return;
    }
    match outcome {
        Err(reason) => host.notify(
            &format!("/{name} failed: {reason}"),
            NotificationType::Error,
        ),
        Ok(outcome) => {
            if outcome.is_error {
                host.notify(
                    &format!("/{name} failed: {}", outcome.text),
                    NotificationType::Error,
                );
            }
            let details = json!({
                "command": name,
                "agent": command.agent,
                "isError": outcome.is_error,
            });
            if let Err(reason) = host.send_result(outcome.text, details) {
                host.notify(
                    &format!("/{name}: could not record the result: {reason}"),
                    NotificationType::Error,
                );
            }
        }
    }
}

async fn run_direct(
    host: &dyn CommandHost,
    overrides: &ModelOverrides,
    name: &str,
    text: String,
    model: Option<String>,
) {
    if let Some(model) = model {
        // The override must cover exactly the turn this command starts.
        host.wait_for_idle().await;
        let previous = host.current_model();
        match host.switch_model(&model).await {
            Ok(true) => overrides.set(previous.filter(|previous| *previous != model).map(
                |previous| PendingRevert {
                    previous,
                    applied: model.clone(),
                },
            )),
            Ok(false) => host.notify(
                &format!("/{name}: the session did not switch to {model}; using the current model"),
                NotificationType::Warning,
            ),
            Err(reason) => host.notify(
                &format!(
                    "/{name}: could not switch to {model} ({reason}); using the current model"
                ),
                NotificationType::Warning,
            ),
        }
    }
    if let Err(reason) = host.send_user_message(text) {
        host.notify(
            &format!("/{name} could not start: {reason}"),
            NotificationType::Error,
        );
        overrides.settle(host).await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::discovery::CommandSource;
    use super::*;
    use maho_ai::utils::abort::AbortController;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tokio::sync::Notify;

    #[derive(Default)]
    struct FakeHost {
        available: Vec<String>,
        model: Mutex<Option<String>>,
        task_tool: bool,
        task_reply: Option<Result<TaskOutcome, String>>,
        block_task: bool,
        task_entered: Arc<Notify>,
        task_cancelled: Arc<Notify>,
        notices: Mutex<Vec<(String, NotificationType)>>,
        user_messages: Mutex<Vec<(String, Option<String>)>>,
        results: Mutex<Vec<(String, Value)>>,
        task_calls: Mutex<Vec<Value>>,
    }

    impl FakeHost {
        fn model(&self) -> Option<String> {
            self.model.lock().unwrap().clone()
        }
        fn notices(&self) -> Vec<(String, NotificationType)> {
            self.notices.lock().unwrap().clone()
        }
    }

    impl CommandHost for FakeHost {
        fn notify(&self, message: &str, kind: NotificationType) {
            self.notices
                .lock()
                .unwrap()
                .push((message.to_owned(), kind));
        }
        fn available_models(&self) -> Vec<String> {
            self.available.clone()
        }
        fn current_model(&self) -> Option<String> {
            self.model()
        }
        fn has_task_tool(&self) -> bool {
            self.task_tool
        }
        fn send_user_message(&self, text: String) -> Result<(), String> {
            let model = self.model();
            self.user_messages.lock().unwrap().push((text, model));
            Ok(())
        }
        fn send_result(&self, text: String, details: Value) -> Result<(), String> {
            self.results.lock().unwrap().push((text, details));
            Ok(())
        }
        fn run_task(
            &self,
            params: Value,
            signal: AbortSignal,
        ) -> HostFuture<'_, Result<TaskOutcome, String>> {
            self.task_calls.lock().unwrap().push(params);
            Box::pin(async move {
                if self.block_task {
                    self.task_entered.notify_one();
                    signal.cancelled().await;
                    self.task_cancelled.notify_one();
                    return Err("cancelled".to_owned());
                }
                self.task_reply.clone().expect("scripted task reply")
            })
        }
        fn switch_model<'a>(&'a self, model: &'a str) -> HostFuture<'a, Result<bool, String>> {
            Box::pin(async move {
                *self.model.lock().unwrap() = Some(model.to_owned());
                Ok(true)
            })
        }
        fn wait_for_idle(&self) -> HostFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    struct Files(tempfile::TempDir);

    impl Files {
        fn new() -> Self {
            Self(tempfile::tempdir().expect("tempdir"))
        }
        fn command(&self, name: &str, body: &str) -> ClaudeCommand {
            let file = self
                .0
                .path()
                .join(format!("{}.md", name.replace(['/', ':'], "_")));
            std::fs::write(&file, body).expect("write");
            ClaudeCommand {
                name: name.to_owned(),
                source: CommandSource::User,
                plugin: None,
                plugin_root: None,
                file,
                description: String::new(),
                argument_hint: None,
                model: None,
                agent: None,
                subtask: false,
                body: body.to_owned(),
                skill_dir: None,
                alias_of: None,
            }
        }
    }

    fn signal() -> AbortSignal {
        AbortController::new().signal()
    }

    async fn run(host: &FakeHost, command: &ClaudeCommand, args: &str) {
        run_command(host, &ModelOverrides::default(), command, args, signal()).await;
    }

    #[tokio::test]
    async fn arguments_replace_placeholders_and_start_a_turn() {
        // Given (T1) greet.md with $ARGUMENTS
        let files = Files::new();
        let host = FakeHost::default();
        let greet = files.command("greet", "Say hi to $ARGUMENTS.");

        // When /greet Ada Lovelace runs
        run(&host, &greet, "Ada Lovelace").await;

        // Then one user message carries the substituted text
        let sent = host.user_messages.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0].0.contains("Say hi to Ada Lovelace."),
            "{}",
            sent[0].0
        );
    }

    #[test]
    fn positional_and_missing_placeholders() {
        // Given (T2) a positional command and a plain one
        let files = Files::new();
        let cmp = files.command("cmp", "Compare $1 with $2");
        let plain = files.command("plain", "Explain this");

        // Then positions are filled, plain text gets the request after a blank line
        assert!(expand(&cmp, "a.rs b.rs").contains("Compare a.rs with b.rs"));
        let with_args = expand(&plain, "the parser");
        let (head, tail) = with_args.split_once("\n\n").expect("blank line");
        assert_eq!(head, "Explain this");
        assert!(tail.contains("the parser"));
        assert_eq!(expand(&plain, "  "), "Explain this");
    }

    #[test]
    fn plugin_root_is_substituted_before_arguments() {
        // Given (T12) a plugin command using the plugin root placeholder
        let files = Files::new();
        let mut run = files.command("demo:run", "Use ${CLAUDE_PLUGIN_ROOT}/bin/tool $ARGUMENTS");
        run.plugin_root = Some(PathBuf::from("/opt/demo"));

        // Then the install directory and the argument land in the text
        assert_eq!(expand(&run, "now"), "Use /opt/demo/bin/tool now");
    }

    #[test]
    fn skill_commands_carry_directory_body_and_request() {
        // Given (T13) a plugin skill command
        let files = Files::new();
        let mut check = files.command("demo:check", "Run the checks in ${CLAUDE_PLUGIN_ROOT}.");
        check.plugin_root = Some(PathBuf::from("/opt/demo"));
        check.skill_dir = Some(PathBuf::from("/opt/demo/skills/check"));

        // When it runs with an argument
        let text = expand(&check, "foo");

        // Then the text names the skill directory, the body and the request
        assert!(text.contains("/opt/demo/skills/check"), "{text}");
        assert!(text.contains("Run the checks in /opt/demo."), "{text}");
        assert!(text.contains("foo"), "{text}");
    }

    #[tokio::test]
    async fn an_agent_routes_through_the_task_tool() {
        // Given (T7) audit.md with agent: explore and a task tool that answers "done"
        let files = Files::new();
        let mut audit = files.command("audit", "Audit $ARGUMENTS");
        audit.agent = Some("explore".into());
        let host = FakeHost {
            task_tool: true,
            task_reply: Some(Ok(TaskOutcome {
                text: "done".into(),
                is_error: false,
            })),
            ..FakeHost::default()
        };

        // When /audit src/lib.rs runs
        run(&host, &audit, "src/lib.rs").await;

        // Then the task tool got the text and agent only, no user message, and a result message
        let calls = host.task_calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            [json!({"task": "Audit src/lib.rs", "agent": "explore"})]
        );
        assert!(host.user_messages.lock().unwrap().is_empty());
        let results = host.results.lock().unwrap().clone();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, "done");
        assert_eq!(results[0].1["command"], "audit");
        assert_eq!(results[0].1["isError"], false);
    }

    #[tokio::test]
    async fn a_subtask_passes_the_resolved_model_and_keeps_the_session_model() {
        // Given (T8) fast.md with subtask: true and an alias that resolves to provider/x-large
        let files = Files::new();
        let mut fast = files.command("fast", "Go");
        fast.subtask = true;
        fast.model = Some(json!("x-large"));
        let host = FakeHost {
            available: vec!["provider/x-large".into(), "other/y".into()],
            model: Mutex::new(Some("other/y".into())),
            task_tool: true,
            task_reply: Some(Ok(TaskOutcome {
                text: "ok".into(),
                is_error: false,
            })),
            ..FakeHost::default()
        };

        // When it runs
        run(&host, &fast, "").await;

        // Then the task call has the model and no agent, and the session model is unchanged
        let calls = host.task_calls.lock().unwrap().clone();
        assert_eq!(calls, [json!({"task": "Go", "model": "provider/x-large"})]);
        assert_eq!(host.model().as_deref(), Some("other/y"));
    }

    #[tokio::test]
    async fn a_missing_or_failing_task_tool_is_one_error_and_no_message() {
        // Given (T9) a routed command in a session without a task tool
        let files = Files::new();
        let mut audit = files.command("audit", "Audit");
        audit.agent = Some("explore".into());
        let missing = FakeHost::default();

        // When it runs, then one error names the command and nothing is sent
        run(&missing, &audit, "").await;
        let notices = missing.notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].1, NotificationType::Error);
        assert!(notices[0].0.contains("/audit"));
        assert!(missing.user_messages.lock().unwrap().is_empty());

        // Given a task tool that fails (unknown agent)
        let failing = FakeHost {
            task_tool: true,
            task_reply: Some(Err("unknown agent explore".into())),
            ..FakeHost::default()
        };
        run(&failing, &audit, "").await;
        let notices = failing.notices();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].0.contains("/audit") && notices[0].0.contains("unknown agent"));
        assert!(failing.user_messages.lock().unwrap().is_empty());
        assert!(failing.results.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn aborting_cancels_the_task_and_posts_no_result() {
        // Given (T10) a routed command whose task blocks until its signal is cancelled
        let files = Files::new();
        let mut audit = files.command("audit", "Audit");
        audit.agent = Some("explore".into());
        let host = Arc::new(FakeHost {
            task_tool: true,
            block_task: true,
            ..FakeHost::default()
        });
        let entered = host.task_entered.clone();
        let cancelled = host.task_cancelled.clone();
        let controller = AbortController::new();
        let entered_wait = entered.notified();
        let cancelled_wait = cancelled.notified();
        let running = {
            let host = host.clone();
            let signal = controller.signal();
            tokio::spawn(async move {
                run_command(
                    host.as_ref(),
                    &ModelOverrides::default(),
                    &audit,
                    "",
                    signal,
                )
                .await;
            })
        };

        // When the task is running and the command's signal aborts
        tokio::time::timeout(std::time::Duration::from_secs(5), entered_wait)
            .await
            .expect("task entered");
        controller.abort(None);

        // Then the task observes the cancellation and the command ends without a result
        tokio::time::timeout(std::time::Duration::from_secs(5), cancelled_wait)
            .await
            .expect("task cancelled");
        tokio::time::timeout(std::time::Duration::from_secs(5), running)
            .await
            .expect("command finished")
            .expect("command task");
        assert!(host.results.lock().unwrap().is_empty());
        assert!(host.notices().is_empty());
    }

    #[tokio::test]
    async fn a_model_override_lasts_one_turn() {
        // Given (T11) big.md with a resolvable model and session model m0
        let files = Files::new();
        let mut big = files.command("big", "Think about $ARGUMENTS");
        big.model = Some(json!("big-model"));
        let host = FakeHost {
            available: vec!["p/m0".into(), "p/big-model".into(), "p/m2".into()],
            model: Mutex::new(Some("p/m0".into())),
            ..FakeHost::default()
        };
        let overrides = ModelOverrides::default();

        // When /big x runs, then its turn starts on the resolved model
        run_command(&host, &overrides, &big, "x", signal()).await;
        let sent = host.user_messages.lock().unwrap().clone();
        assert_eq!(sent[0].1.as_deref(), Some("p/big-model"));

        // When the turn settles, then the session is back on m0
        overrides.settle(&host).await;
        assert_eq!(host.model().as_deref(), Some("p/m0"));

        // When the user switches to m2 during the turn, then m2 stays
        run_command(&host, &overrides, &big, "x", signal()).await;
        *host.model.lock().unwrap() = Some("p/m2".into());
        overrides.settle(&host).await;
        assert_eq!(host.model().as_deref(), Some("p/m2"));
    }

    #[tokio::test]
    async fn an_unknown_model_warns_once_and_runs_on_the_current_model() {
        // Given big.md with model: nonsense
        let files = Files::new();
        let mut big = files.command("big", "Think");
        big.model = Some(json!("nonsense"));
        let host = FakeHost {
            available: vec!["p/m0".into()],
            model: Mutex::new(Some("p/m0".into())),
            ..FakeHost::default()
        };

        // When it runs
        run(&host, &big, "x").await;

        // Then one warning names the command and the value and the turn runs on m0
        let notices = host.notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].1, NotificationType::Warning);
        assert!(notices[0].0.contains("/big") && notices[0].0.contains("nonsense"));
        let sent = host.user_messages.lock().unwrap().clone();
        assert_eq!(sent[0].1.as_deref(), Some("p/m0"));
    }

    #[test]
    fn inherit_and_blank_models_mean_no_override() {
        let available = vec!["anthropic/claude-sonnet-4-5".to_owned()];
        assert_eq!(
            resolve_model(Some(&json!("Inherit")), &available),
            ModelChoice::Inherit
        );
        assert_eq!(
            resolve_model(Some(&json!("  ")), &available),
            ModelChoice::Inherit
        );
        assert_eq!(
            resolve_model(Some(&json!(3)), &available),
            ModelChoice::Inherit
        );
        assert_eq!(
            resolve_model(Some(&json!("sonnet")), &available),
            ModelChoice::Resolved("anthropic/claude-sonnet-4-5".into())
        );
    }

    #[tokio::test]
    async fn a_removed_file_reports_that_the_command_no_longer_exists() {
        // Given a registered command whose file was deleted before /reload
        let files = Files::new();
        let greet = files.command("greet", "hi");
        std::fs::remove_file(&greet.file).expect("remove");
        let host = FakeHost::default();

        // When it runs, then it reports that it no longer exists and sends nothing
        run(&host, &greet, "").await;
        assert!(host.notices()[0].0.contains("no longer exists"));
        assert!(host.user_messages.lock().unwrap().is_empty());
    }
}
