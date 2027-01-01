//! Given/when/then tests for skill pointers (spec §7.3).

use maho_ext_api::{
    EventBus, EventKind, Extension, ExtensionApi, ExtensionRuntime, ExtensionSessionProfile,
    LoadedExtension, SourceInfo,
};
use maho_skills::pointers::{
    BROWSER_POINTER_TYPE, LOOP_POINTER_TYPE, PLAN_POINTER_TYPE, RESEARCH_POINTER_TYPE,
    SkillPointerExtension, ULTIMATE_BROWSING_POINTER_TYPE, is_binding_research, pointer_blocks,
    steer_text,
};
use std::path::Path;
use std::time::Duration;

const STATE: &str = ".omo/ulw-loop/sess-1/";

fn root_with(skills: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("dir");
    for skill in skills {
        let file = dir.path().join(skill).join("SKILL.md");
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(file, "---\nname: x\n---\n").expect("write");
    }
    dir
}

fn all_skills() -> tempfile::TempDir {
    root_with(&[
        "ulw-plan",
        "ulw-loop",
        "ulw-research",
        "browser",
        "ultimate-browsing",
    ])
}

fn types(text: &str, root: &Path) -> Vec<&'static str> {
    pointer_blocks(text, Some(root), STATE)
        .into_iter()
        .map(|block| block.custom_type)
        .collect()
}

#[test]
fn loop_mention_points_at_the_skill_file_and_session_state() {
    // Given "ulw loop the flaky test", when pointers are computed, then one ulw-loop pointer names
    // the skill file under the root and the session's state directory.
    let root = all_skills();
    let blocks = pointer_blocks("ulw loop the flaky test", Some(root.path()), STATE);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].custom_type, LOOP_POINTER_TYPE);
    let file = root.path().join("ulw-loop").join("SKILL.md");
    assert!(blocks[0].text.contains(&file.display().to_string()));
    assert!(blocks[0].text.contains(STATE));
}

#[test]
fn negated_mentions_are_skipped() {
    let root = all_skills();
    assert_eq!(
        types("don't use ulw-plan, run ulw-loop", root.path()),
        vec![LOOP_POINTER_TYPE]
    );
}

#[test]
fn quoted_code_and_path_mentions_send_nothing() {
    let root = all_skills();
    for text in [
        "`ulw-loop` is a CLI",
        "see .omo/ulw-plan/x.md",
        "```\nulw-loop status\n```",
    ] {
        assert!(types(text, root.path()).is_empty(), "{text:?}");
    }
}

#[test]
fn binding_research_gets_the_mode_block_and_both_companions() {
    let root = all_skills();
    let blocks = pointer_blocks("run ulw research on caching", Some(root.path()), STATE);
    let kinds: Vec<&str> = blocks.iter().map(|block| block.custom_type).collect();
    assert_eq!(
        kinds,
        vec![
            RESEARCH_POINTER_TYPE,
            BROWSER_POINTER_TYPE,
            ULTIMATE_BROWSING_POINTER_TYPE
        ]
    );
    assert!(blocks[0].text.starts_with("<omo-ulw-research-mode>"));

    let question = pointer_blocks("run ulw research on caching?", Some(root.path()), STATE);
    assert!(question[0].text.starts_with("<omo-ulw-research-pointer>"));
}

#[test]
fn binding_form_vectors() {
    assert!(is_binding_research(
        "start ulw research for the cache layer"
    ));
    assert!(is_binding_research("ulw research\u{b85c} \u{b3cc}\u{b824}"));
    assert!(is_binding_research("/ulw-research the cache"));
    assert!(is_binding_research("[Pasted text #1] /skill:ulw-research"));
    assert!(!is_binding_research("what does ulw research do"));
    assert!(!is_binding_research("run ulw research on caching?"));
}

#[test]
fn an_already_loaded_skill_gets_no_pointer() {
    let root = all_skills();
    assert!(!types("/skill:ulw-loop go", root.path()).contains(&LOOP_POINTER_TYPE));
}

#[test]
fn skills_that_do_not_ship_get_no_pointer() {
    let root = root_with(&["ulw-loop"]);
    assert!(types("ulw plan the release", root.path()).is_empty());
    assert_eq!(types("ulw loop it", root.path()), vec![LOOP_POINTER_TYPE]);
}

#[test]
fn delegated_sessions_register_nothing() {
    let dir = tempfile::tempdir().expect("dir");
    let mut profile = ExtensionSessionProfile::default();
    profile.session_context.insert("role".into(), "task".into());
    let mut api = ExtensionApi::new(
        LoadedExtension::new(
            "<builtin:skill-pointers>",
            dir.path().into(),
            SourceInfo::default(),
        ),
        profile,
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    SkillPointerExtension::default().register(&mut api);
    assert!(!api.registered.handlers.contains_key(&EventKind::Input));
}

#[test]
fn task_children_register_nothing() {
    // Given a maho-task child environment (task id and depth set) and a top-level one.
    let register = |extension: SkillPointerExtension| {
        let dir = tempfile::tempdir().expect("dir");
        let mut api = ExtensionApi::new(
            LoadedExtension::new(
                "<builtin:skill-pointers>",
                dir.path().into(),
                SourceInfo::default(),
            ),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        );
        extension.register(&mut api);
        api.registered.handlers.contains_key(&EventKind::Input)
    };
    let child = |name: &str| match name {
        "MHC_TASK_ID" => Some("Child".to_owned()),
        "MHC_TASK_DEPTH" => Some("1".to_owned()),
        _ => None,
    };
    let depth_only = |name: &str| (name == "MHC_TASK_DEPTH").then(|| "2".to_owned());
    // When the pointer hook registers.
    // Then a child gets no input hook, and the top-level session does.
    assert!(!register(
        SkillPointerExtension::default().with_environment(child)
    ));
    assert!(!register(
        SkillPointerExtension::default().with_environment(depth_only)
    ));
    assert!(register(
        SkillPointerExtension::default().with_environment(|_| None)
    ));
}

#[test]
fn a_streaming_steer_ends_with_the_pointer_block() {
    let root = all_skills();
    let blocks = pointer_blocks("ulw plan this", Some(root.path()), STATE);
    assert_eq!(blocks[0].custom_type, PLAN_POINTER_TYPE);
    let text = steer_text("ulw plan this", blocks);
    assert!(text.starts_with("ulw plan this\n<omo-ulw-plan-pointer>"));
    assert!(text.ends_with("</omo-ulw-plan-pointer>"));
}

#[test]
fn a_pasted_back_pointer_triggers_nothing() {
    let root = all_skills();
    let echoed = pointer_blocks("ulw loop the flaky test", Some(root.path()), STATE)
        .remove(0)
        .text;
    assert!(types(&echoed, root.path()).is_empty());
}

async fn pointer_entries(extension: SkillPointerExtension, prompt: &str) -> Vec<serde_json::Value> {
    use maho_test_support::faux::{FauxResponse, FauxScript};
    use maho_test_support::faux_session::FauxSession;
    let handle = FauxSession::new(FauxScript {
        name: "skill-pointers".into(),
        prompt: prompt.into(),
        responses: vec![FauxResponse {
            content: "Loaded.".into(),
            stop_reason: "stop".into(),
        }],
    })
    .with_native_extension(maho_ext_host::loader::NativeExtensionFactory {
        path: "<builtin:skill-pointers>".into(),
        source_info: SourceInfo::default(),
        extension: Box::new(extension),
    })
    .run_native_handle()
    .await
    .expect("native faux session");
    tokio::time::timeout(Duration::from_secs(20), handle.prompt(prompt.to_owned()))
        .await
        .expect("the prompt finishes in time")
        .expect("prompt task")
        .expect("prompt");
    let entries = handle
        .entries()
        .into_iter()
        .filter(|entry| entry["type"] == "custom_message")
        .collect();
    handle.close().await;
    entries
}

#[tokio::test]
async fn a_real_prompt_gets_the_loop_pointer_and_a_task_child_does_not() {
    // Given the pointer hook mounted in a faux session with a root that ships ulw-loop.
    let root = all_skills();
    let with_root = |mut extension: SkillPointerExtension| {
        extension.skills = maho_skills::SkillsExtension {
            bundled_root: Some(root.path().to_path_buf()),
            ..maho_skills::SkillsExtension::default()
        };
        extension
    };
    // When a top-level session and a maho-task child are each prompted "ulw loop the flaky test".
    let top = pointer_entries(
        with_root(SkillPointerExtension::default().with_environment(|_| None)),
        "ulw loop the flaky test",
    )
    .await;
    let child = pointer_entries(
        with_root(
            SkillPointerExtension::default().with_environment(|name| match name {
                "MHC_TASK_ID" => Some("Child".to_owned()),
                "MHC_TASK_DEPTH" => Some("1".to_owned()),
                _ => None,
            }),
        ),
        "ulw loop the flaky test",
    )
    .await;
    // Then the top-level session records one hidden loop pointer and the child none.
    let loops = |entries: &[serde_json::Value]| {
        entries
            .iter()
            .filter(|entry| entry["customType"] == LOOP_POINTER_TYPE)
            .count()
    };
    assert_eq!(loops(&top), 1, "{top:?}");
    assert_eq!(loops(&child), 0, "{child:?}");
}
