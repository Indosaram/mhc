//! Model-profile outcomes go to the session log, never to stderr (spec profile-config-onboarding
//! §3 D3).

use maho_ext_api::*;
use maho_model_select::ext::{LOG_EVENT, LogRecord, ProfileLog, apply_session_profile, report_for};
use maho_model_select::probe::{ProbeFailure, ProbeReason};
use maho_model_select::{Exclusions, ProfileResolution, merge_profiles, resolve_default};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};

struct FixtureSession;
impl ToolSessionManager for FixtureSession {
    fn session_id(&self) -> &str {
        "profile-log"
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}
impl SessionManager for FixtureSession {
    fn get_entries(&self) -> Vec<SessionEntry> {
        vec![]
    }
    fn get_branch(&self) -> Vec<SessionEntry> {
        vec![]
    }
    fn get_leaf_id(&self) -> Option<String> {
        None
    }
    fn get_session_name(&self) -> Option<String> {
        None
    }
}

struct FixtureRegistry;
impl ModelRegistry for FixtureRegistry {
    fn get_all(&self) -> Vec<Model> {
        vec![]
    }
    fn get_available(&self) -> Vec<Model> {
        vec![]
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

struct FixtureUi;
impl ExtensionUi for FixtureUi {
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
        Box::pin(async { Err("fixture UI unavailable".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

fn context(agent_dir: &Path) -> ExtensionContext {
    ExtensionContext {
        ui: Arc::new(FixtureUi),
        mode: ExtensionMode::Json,
        has_ui: false,
        cwd: agent_dir.into(),
        agent_dir: agent_dir.into(),
        session_manager: Arc::new(FixtureSession),
        model_registry: Arc::new(FixtureRegistry),
        model: None,
        thinking_level: None,
        service_tier: None,
        effective_service_tier: None,
        scoped_models: vec![],
        goal_store_file: None,
        loaded_extension_paths: vec![],
        signal: None,
        steering_signal: None,
        is_idle_fn: Arc::new(|| true),
        wait_for_idle_fn: Arc::new(|| Box::pin(async {})),
        is_project_trusted_fn: Arc::new(|| false),
        is_compacting_fn: Arc::new(|| false),
        get_system_prompt_fn: Arc::new(String::new),
        get_system_prompt_options_fn: Arc::new(BuildSystemPromptOptions::default),
        registered_mcp_servers: vec![],
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}

/// Captures the process stderr writer for the guard's lifetime.
struct StderrCapture {
    text: Arc<Mutex<String>>,
    previous: Option<maho_tui::process_stdio::StreamWrite>,
}

impl StderrCapture {
    fn install() -> Self {
        let text = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&text);
        let previous = maho_tui::process_stdio::set_stderr_writer(Arc::new(move |t: &str| {
            sink.lock().expect("stderr").push_str(t)
        }));
        Self {
            text,
            previous: Some(previous),
        }
    }

    fn captured(&self) -> String {
        self.text.lock().expect("stderr").clone()
    }
}

impl Drop for StderrCapture {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            maho_tui::process_stdio::set_stderr_writer(previous);
        }
    }
}

fn records(agent_dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(agent_dir.join("logs/session.log"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("json line"))
        .collect()
}

fn with_action<'a>(records: &'a [Value], action: &str) -> Vec<&'a Value> {
    records
        .iter()
        .filter(|r| r["event"] == LOG_EVENT && r["action"] == action)
        .collect()
}

#[tokio::test]
async fn given_a_json_session_with_an_unknown_profile_when_the_handler_runs_then_only_the_log_records_it()
 {
    let agent = tempfile::tempdir().expect("agent dir");
    let stderr = StderrCapture::install();
    let api = ExtensionApi::new(
        LoadedExtension::new("model-profile", agent.path().into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    let ctx = context(agent.path());
    apply_session_profile(&api, &ctx, &json!({"model_profile": "no-such-lane"})).await;
    let captured = stderr.captured();
    drop(stderr);
    assert_eq!(captured, "");
    let records = records(agent.path());
    assert_eq!(with_action(&records, "unknown").len(), 1, "{records:?}");
    assert!(
        records.iter().all(|r| r["event"] == LOG_EVENT),
        "{records:?}"
    );
}

#[test]
fn given_an_applied_profile_then_the_record_names_provider_and_model_without_stderr() {
    let agent = tempfile::tempdir().expect("agent dir");
    let stderr = StderrCapture::install();
    let profiles = merge_profiles(None);
    let result = ProfileResolution::Resolved {
        profile: "daily-normal".into(),
        provider: "anthropic".into(),
        model_id: "claude-opus-5-5".into(),
        reasoning: Some("medium".into()),
        skipped: vec!["anthropic-subscription/claude-opus-5-5".into()],
        pinned: false,
    };
    let log = ProfileLog::new(agent.path());
    log.record(&report_for(&result, &profiles, &[], false, false).log);
    let captured = stderr.captured();
    drop(stderr);
    assert_eq!(captured, "");
    let records = records(agent.path());
    let applied = with_action(&records, "applied");
    assert_eq!(applied.len(), 1, "{records:?}");
    assert_eq!(applied[0]["provider"], "anthropic");
    assert_eq!(applied[0]["model"], "claude-opus-5-5");
    assert_eq!(applied[0]["count"], 1);
}

#[test]
fn given_an_unavailable_profile_with_a_probe_failure_then_both_are_recorded() {
    let agent = tempfile::tempdir().expect("agent dir");
    let stderr = StderrCapture::install();
    let profiles = merge_profiles(None);
    let failure = ProbeFailure {
        provider: "anthropic".into(),
        model: "claude-opus-5-5".into(),
        reason: ProbeReason::Credentials,
        fingerprint: "AuthError:none".into(),
    };
    let result = resolve_default(&profiles, &[], &Exclusions::default(), &[]);
    let log = ProfileLog::new(agent.path());
    log.record(&LogRecord::skipped_candidate(&failure));
    log.record(&report_for(&result, &profiles, &[failure], false, true).log);
    let captured = stderr.captured();
    drop(stderr);
    assert_eq!(captured, "");
    let records = records(agent.path());
    let skipped = with_action(&records, "skipped_candidate");
    assert_eq!(skipped.len(), 1, "{records:?}");
    assert_eq!(skipped[0]["reason"], "credentials");
    let unavailable = with_action(&records, "unavailable");
    assert_eq!(unavailable.len(), 1, "{records:?}");
    assert_eq!(unavailable[0]["count"], 1);
}
