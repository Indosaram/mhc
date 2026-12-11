//! Claude Code commands through a real native session (docs/cleanroom/specs/claude-code-compat.md
//! T1, T4, T6, T10, T11, T15, T17): discovery runs on `resources_discover`, commands appear in the
//! session's command catalog, a direct command starts a turn with its expanded text and a routed
//! command's task stops on a session abort.

use maho_ext_api::{
    AgentToolResult, Extension, ExtensionApi, SourceInfo, ToolDefinition, ToolError,
};
use maho_ext_hooks::claude_plugins::ClaudeLocations;
use maho_ext_host::loader::NativeExtensionFactory;
use maho_skills::{ClaudeCompatExtension, SkillsExtension};
use maho_test_support::faux::{FauxResponse, FauxScript};
use maho_test_support::faux_session::{FauxSession, NativeSession};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

const BOUND: Duration = Duration::from_secs(10);

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, text).expect("write");
}

fn locations(root: &Path) -> ClaudeLocations {
    ClaudeLocations {
        claude_dir: root.join("claude"),
        home: root.join("home"),
    }
}

/// The session with the skills and Claude extensions; Claude notes go to `<root>/debug.log`.
fn session(root: &Path) -> FauxSession {
    let skills_root = root.join("bundled-skills");
    std::fs::create_dir_all(&skills_root).expect("bundled root");
    FauxSession::new(FauxScript {
        name: "claude-commands".into(),
        prompt: "seed".into(),
        responses: vec![FauxResponse {
            content: "done".into(),
            stop_reason: "stop".into(),
        }],
    })
    .with_native_extension(NativeExtensionFactory {
        path: "<builtin:skills>".into(),
        source_info: SourceInfo::default(),
        extension: Box::new(SkillsExtension {
            bundled_root: Some(skills_root),
            ..SkillsExtension::default()
        }),
    })
    .with_native_extension(NativeExtensionFactory {
        path: "<builtin:claude-compat>".into(),
        source_info: SourceInfo::default(),
        extension: Box::new(ClaudeCompatExtension {
            locations: Some(locations(root)),
            debug_log: Some(root.join("debug.log")),
        }),
    })
}

async fn boot(root: &Path) -> NativeSession {
    session(root)
        .run_native_handle()
        .await
        .expect("native session")
}

async fn discover(handle: &NativeSession) -> Vec<String> {
    tokio::time::timeout(BOUND, handle.discover_skills())
        .await
        .expect("bounded discovery")
        .expect("discovery")
}

fn listed(handle: &NativeSession, name: &str) -> Option<String> {
    handle
        .agent_session()
        .get_commands()
        .into_iter()
        .find(|command| command.name == name)
        .map(|command| command.description.unwrap_or_default())
}

fn user_texts(handle: &NativeSession) -> Vec<String> {
    handle
        .messages()
        .iter()
        .filter(|message| message.role() == "user")
        .map(|message| {
            let value = serde_json::to_value(message).expect("message json");
            match &value["content"] {
                serde_json::Value::String(text) => text.clone(),
                serde_json::Value::Array(parts) => parts
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            }
        })
        .collect()
}

#[tokio::test]
async fn a_user_command_is_listed_and_starts_a_turn_with_its_arguments() {
    // Given (T1) <claude>/commands/greet.md without front matter
    let root = tempfile::tempdir().expect("root");
    write(
        &root.path().join("claude/commands/greet.md"),
        "Say hi to $ARGUMENTS.",
    );
    let handle = boot(root.path()).await;
    discover(&handle).await;

    // Then get_commands lists greet with its first line and the user label
    let description = listed(&handle, "greet").expect("greet listed");
    assert!(
        description.contains("Say hi to $ARGUMENTS."),
        "{description}"
    );
    assert!(description.contains("user"), "{description}");

    // When /greet Ada Lovelace runs
    handle
        .execute_command("greet", "Ada Lovelace")
        .await
        .expect("command");
    tokio::time::timeout(BOUND, handle.agent_session().wait_for_idle())
        .await
        .expect("turn settled");

    // Then the turn's user message carries the substituted text
    let texts = user_texts(&handle);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("Say hi to Ada Lovelace.")),
        "{texts:?}"
    );
    handle.close().await;
}

#[tokio::test]
async fn built_in_and_extension_names_stay_with_their_owners() {
    // Given (T6) Claude commands named like the built-in /model and the skills extension's /skill
    let root = tempfile::tempdir().expect("root");
    write(
        &root.path().join("claude/commands/model.md"),
        "pick a model",
    );
    write(&root.path().join("claude/commands/skill.md"), "skill file");
    let handle = boot(root.path()).await;
    discover(&handle).await;

    // Then no Claude-sourced model or skill command is listed; /skill is still the extension's
    assert!(listed(&handle, "model").is_none());
    let skill = listed(&handle, "skill").expect("skills extension command");
    assert!(!skill.contains("(user)"), "{skill}");
    handle.close().await;
}

#[tokio::test]
async fn the_claude_skill_root_is_contributed() {
    // Given (T15) a user skill under <claude>/skills
    let root = tempfile::tempdir().expect("root");
    write(
        &root.path().join("claude/skills/a/SKILL.md"),
        "---\nname: a\ndescription: the a skill\n---\nA",
    );
    let handle = boot(root.path()).await;

    // When resources are discovered, then the Claude skills directory is a skill root
    let roots = discover(&handle).await;
    let expected = root.path().join("claude/skills");
    assert!(
        roots.iter().any(|path| Path::new(path) == expected),
        "{roots:?}"
    );
    handle.close().await;
}

#[tokio::test]
async fn rediscovery_drops_removed_files_and_adds_new_ones() {
    // Given (T17) a session with greet registered
    let root = tempfile::tempdir().expect("root");
    let commands = root.path().join("claude/commands");
    write(&commands.join("greet.md"), "Say hi");
    let handle = boot(root.path()).await;
    discover(&handle).await;
    assert!(listed(&handle, "greet").is_some());

    // When greet.md is deleted, hello.md added and resources are discovered again
    std::fs::remove_file(commands.join("greet.md")).expect("remove");
    write(&commands.join("hello.md"), "Say hello");
    discover(&handle).await;

    // Then hello is listed and greet is not
    assert!(listed(&handle, "hello").is_some());
    assert!(listed(&handle, "greet").is_none());
    handle.close().await;
}

#[tokio::test]
async fn a_refused_name_is_noted_in_the_debug_log() {
    // Given a Claude command named like the built-in /model
    let root = tempfile::tempdir().expect("root");
    write(
        &root.path().join("claude/commands/model.md"),
        "pick a model",
    );
    let handle = boot(root.path()).await;

    // When resources are discovered
    discover(&handle).await;

    // Then the refusal is a debug log note naming the command (not a stderr line)
    let log = std::fs::read_to_string(root.path().join("debug.log")).expect("debug log");
    assert!(log.contains("claude-compat: /model from"), "{log}");
    assert!(log.contains("not registered"), "{log}");
    handle.close().await;
}

#[tokio::test]
async fn listing_carries_the_argument_hint() {
    // Given (T4) deploy.md with a description and an argument hint
    let root = tempfile::tempdir().expect("root");
    write(
        &root.path().join("claude/commands/deploy.md"),
        "---\ndescription: Ship it\nargument-hint: <env>\n---\nDeploy $ARGUMENTS",
    );
    let handle = boot(root.path()).await;
    discover(&handle).await;

    // Then the session's command catalog (what autocomplete reads) has the description and hint
    let deploy = handle
        .agent_session()
        .get_commands()
        .into_iter()
        .find(|command| command.name == "deploy")
        .expect("deploy listed");
    assert!(
        deploy
            .description
            .as_deref()
            .unwrap_or_default()
            .contains("Ship it"),
        "{deploy:?}"
    );
    assert_eq!(deploy.argument_hint.as_deref(), Some("<env>"));
    handle.close().await;
}

#[tokio::test]
async fn a_model_override_leaves_the_saved_default_model_alone() {
    // Given (T11) a command whose model key names the session's model, and no saved default
    let root = tempfile::tempdir().expect("root");
    let handle = boot(root.path()).await;
    let current = handle.agent_session().model();
    let reference = format!("{}/{}", current.provider, current.id);
    assert!(
        handle
            .agent_session()
            .model_registry()
            .get_available()
            .iter()
            .any(|model| model.provider == current.provider && model.id == current.id),
        "the session model must be available for the override to apply"
    );
    let saved = |handle: &NativeSession| {
        handle
            .agent_session()
            .with_settings_manager(|settings| settings.get_value("defaultModel").cloned())
    };
    let before = saved(&handle);
    assert_ne!(
        before.as_ref().and_then(serde_json::Value::as_str),
        Some(current.id.as_str())
    );
    write(
        &root.path().join("claude/commands/big.md"),
        &format!("---\nmodel: {reference}\n---\nThink about $ARGUMENTS"),
    );
    discover(&handle).await;

    // When /big x runs and its turn settles
    handle.execute_command("big", "x").await.expect("command");
    tokio::time::timeout(BOUND, handle.agent_session().wait_for_idle())
        .await
        .expect("turn settled");

    // Then the saved default model is unchanged
    assert_eq!(saved(&handle), before);
    handle.close().await;
}

/// A `task` tool that runs until its call is aborted.
struct BlockingTask {
    entered: Arc<Notify>,
    cancelled: Arc<Notify>,
}

impl Extension for BlockingTask {
    fn register(&self, api: &mut ExtensionApi) {
        let definition = ToolDefinition::new(
            "task",
            "Runs until aborted.",
            serde_json::json!({"type": "object"}),
            Arc::new(|_| Box::pin(async { Err(ToolError::Message("context required".into())) })),
        );
        let (entered, cancelled) = (self.entered.clone(), self.cancelled.clone());
        api.register_tool_with_extension_context(
            definition,
            Arc::new(move |_id, _params, signal, _update, _ctx| {
                let (entered, cancelled) = (entered.clone(), cancelled.clone());
                Box::pin(async move {
                    let signal = signal.expect("a routed task carries a signal");
                    entered.notify_one();
                    signal.cancelled().await;
                    cancelled.notify_one();
                    Ok(AgentToolResult::text("finished after the abort"))
                })
            }),
        )
        .expect("task tool");
    }
}

#[tokio::test]
async fn a_session_abort_cancels_a_routed_command_and_posts_no_result() {
    // Given (T10) audit.md routed to an agent and a task tool that runs until aborted
    let root = tempfile::tempdir().expect("root");
    write(
        &root.path().join("claude/commands/audit.md"),
        "---\nagent: explore\n---\nAudit $ARGUMENTS",
    );
    let entered = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    let handle = session(root.path())
        .with_native_extension(NativeExtensionFactory {
            path: "blocking-task".into(),
            source_info: SourceInfo::default(),
            extension: Box::new(BlockingTask {
                entered: entered.clone(),
                cancelled: cancelled.clone(),
            }),
        })
        .run_native_handle()
        .await
        .expect("native session");
    discover(&handle).await;

    // When /audit runs as a prompt and the session is aborted while its task runs
    let running = handle.prompt("/audit src/lib.rs".into());
    tokio::time::timeout(BOUND, entered.notified())
        .await
        .expect("the task started");
    tokio::time::timeout(BOUND, handle.agent_session().abort())
        .await
        .expect("abort returned");

    // Then the task sees the abort, the prompt ends and no command result is posted
    tokio::time::timeout(BOUND, cancelled.notified())
        .await
        .expect("the task was cancelled");
    tokio::time::timeout(BOUND, running)
        .await
        .expect("the prompt ended")
        .expect("prompt task")
        .expect("prompt");
    let results: Vec<_> = handle
        .entries()
        .into_iter()
        .filter(|entry| entry["customType"] == "claude_command_result")
        .collect();
    assert!(results.is_empty(), "{results:?}");
    handle.close().await;
}
