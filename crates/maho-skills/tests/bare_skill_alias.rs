//! End-to-end coverage for docs/cleanroom/specs/skills.md D5: the alias must survive the session's
//! own unknown-command guard, which only a real `prompt()` can prove.

use maho_ext_api::SourceInfo;
use maho_ext_host::loader::NativeExtensionFactory;
use maho_skills::SkillsExtension;
use maho_test_support::faux::{FauxResponse, FauxScript};
use maho_test_support::faux_session::{FauxSession, NativeSession};
use std::path::Path;
use std::time::Duration;

fn skills_root(skills: &[&str]) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("skills root");
    for name in skills {
        let dir = root.path().join(name);
        std::fs::create_dir_all(&dir).expect("skill dir");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: the {name} skill\n---\n\nRun {name}.\n"),
        )
        .expect("skill file");
    }
    root
}

fn extension(root: &Path) -> NativeExtensionFactory {
    NativeExtensionFactory {
        path: "<builtin:skills>".into(),
        source_info: SourceInfo::default(),
        extension: Box::new(SkillsExtension {
            bundled_root: Some(root.to_path_buf()),
            ..SkillsExtension::default()
        }),
    }
}

async fn boot(root: &Path) -> NativeSession {
    boot_with(root, Vec::new()).await
}

async fn boot_with(
    root: &Path,
    templates: Vec<maho_core::prompt_templates::PromptTemplate>,
) -> NativeSession {
    let handle = FauxSession::new(FauxScript {
        name: "bare-skill-alias".into(),
        prompt: "seed".into(),
        responses: vec![FauxResponse {
            content: "done".into(),
            stop_reason: "stop".into(),
        }],
    })
    .with_native_extension(extension(root))
    .run_native_handle()
    .await
    .expect("native session");
    // The faux harness builds the session without the CLI's resource pass, so the bundled root
    // reaches `state().skills` through the loader the CLI uses rather than through discovery.
    let cwd = handle.cwd().to_string_lossy().into_owned();
    let loaded = maho_core::skills::load_skills(&maho_core::skills::LoadSkillsOptions {
        cwd: cwd.clone(),
        agent_dir: cwd,
        skill_paths: vec![root.to_string_lossy().into_owned()],
        include_defaults: false,
    });
    handle
        .agent_session()
        .set_prompt_resources(templates, loaded.skills);
    handle
}

async fn prompt(handle: &NativeSession, text: &str) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(10), handle.prompt(text.to_owned()))
        .await
        .expect("bounded prompt")
        .expect("prompt task")
}

fn first_user_text(handle: &NativeSession) -> String {
    let messages = handle.messages();
    let message = messages
        .iter()
        .find(|message| message.role() == "user")
        .expect("a user turn");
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
}

#[tokio::test]
async fn a_bare_skill_name_is_accepted_where_the_refusal_would_have_fired() {
    let root = skills_root(&["ulw-execute"]);
    let handle = boot(root.path()).await;
    prompt(&handle, "/ulw-execute plan-name --worktree /abs")
        .await
        .expect("accepted");
    let text = first_user_text(&handle);
    assert!(
        text.contains("<skill-instruction name=\"ulw-execute\""),
        "{text}"
    );
    assert!(text.contains("Run ulw-execute."), "{text}");
    assert!(
        text.contains("<user-request>\nplan-name --worktree /abs\n</user-request>"),
        "{text}"
    );
    handle.close().await;
}

#[tokio::test]
async fn an_unknown_bare_name_is_still_refused() {
    let root = skills_root(&["ulw-execute"]);
    let handle = boot(root.path()).await;
    let error = prompt(&handle, "/nope plan").await.expect_err("refused");
    assert!(error.contains("Unknown command /nope"), "{error}");
    handle.close().await;
}

#[tokio::test]
async fn a_prompt_template_that_owns_the_name_wins() {
    let root = skills_root(&["ulw-execute"]);
    let template = maho_core::prompt_templates::PromptTemplate {
        name: "ulw-execute".into(),
        description: "the template".into(),
        argument_hint: None,
        requires_arguments: false,
        content: "template body".into(),
        source_info: maho_core::source_info::SourceInfo::default(),
        file_path: "/prompts/ulw-execute.md".into(),
    };
    let handle = boot_with(root.path(), vec![template]).await;
    prompt(&handle, "/ulw-execute plan-name")
        .await
        .expect("accepted");
    let text = first_user_text(&handle);
    // The template expands as itself: the alias must not turn a registered command into a skill.
    assert!(text.contains("template body"), "{text}");
    assert!(!text.contains("<skill-instruction"), "{text}");
    handle.close().await;
}

#[tokio::test]
async fn the_namespaced_form_behaves_the_same() {
    let root = skills_root(&["ulw-execute"]);
    let handle = boot(root.path()).await;
    prompt(&handle, "/skill:ulw-execute plan-name")
        .await
        .expect("accepted");
    let text = first_user_text(&handle);
    assert!(
        text.contains("<skill-instruction name=\"ulw-execute\""),
        "{text}"
    );
    assert!(
        text.contains("<user-request>\nplan-name\n</user-request>"),
        "{text}"
    );
    handle.close().await;
}
