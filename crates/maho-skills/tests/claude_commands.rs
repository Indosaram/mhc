//! Claude Code commands through a real native session (docs/cleanroom/specs/claude-code-compat.md
//! T1, T6, T15, T17): discovery runs on `resources_discover`, commands appear in the session's
//! command catalog and a direct command starts a turn with its expanded text.

use maho_ext_api::SourceInfo;
use maho_ext_hooks::claude_plugins::ClaudeLocations;
use maho_ext_host::loader::NativeExtensionFactory;
use maho_skills::{ClaudeCompatExtension, SkillsExtension};
use maho_test_support::faux::{FauxResponse, FauxScript};
use maho_test_support::faux_session::{FauxSession, NativeSession};
use std::path::Path;
use std::time::Duration;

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

async fn boot(root: &Path) -> NativeSession {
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
        }),
    })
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
