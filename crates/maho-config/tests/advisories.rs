//! Legacy OpenCode-edition files and the Devin lane advisory at startup (spec
//! profile-config-onboarding §9, D12).

mod common;

use common::Tree;
use maho_config::ext::advisories::{LEGACY_FILES_DETECTED, is_unserved_devin_lane};
use maho_config::ext::notices::{ConfigLoader, MigrationRunner, startup_notices};
use maho_config::ext::{NoticeLevel, StartupNotice};
use maho_config::migrate::plans::StartupMigration;
use maho_config::{Env, LoadOptions, load};
use std::path::Path;
use std::sync::Arc;

fn no_migration() -> MigrationRunner {
    Arc::new(|_, _, _| StartupMigration::default())
}

fn loader() -> ConfigLoader {
    Arc::new(|cwd, env| {
        load(
            &LoadOptions::new(cwd)
                .with_env(env.clone())
                .with_account_home(None)
                .with_catalog(true),
        )
    })
}

fn notices(cwd: &Path, env: Env) -> Vec<StartupNotice> {
    startup_notices(cwd, env, &no_migration(), &loader())
}

fn legacy_warnings(notices: &[StartupNotice]) -> Vec<&StartupNotice> {
    notices
        .iter()
        .filter(|n| n.level == NoticeLevel::Warning && n.text.contains("OpenCode"))
        .collect()
}

#[test]
fn given_a_legacy_file_when_starting_twice_then_it_is_reported_once_and_left_in_place() {
    let t = Tree::new();
    let first = t.write("home/.config/opencode/oh-my-opencode.json", "{}");
    let cwd = t.mkdir("home/work");

    let start = notices(&cwd, t.env());
    let warnings = legacy_warnings(&start);
    assert_eq!(warnings.len(), 1, "{start:?}");
    assert!(warnings[0].text.contains(&first.display().to_string()));
    assert!(warnings[0].text.contains("~/.omo/omo.jsonc"));
    assert!(first.is_file());
    let user = std::fs::read_to_string(t.home.join(".omo/omo.jsonc")).expect("user config");
    assert!(user.contains(LEGACY_FILES_DETECTED), "{user}");

    let again = notices(&cwd, t.env());
    assert!(legacy_warnings(&again).is_empty(), "{again:?}");

    let second = t.write("home/.config/opencode/oh-my-openagent.jsonc", "{}");
    let changed = notices(&cwd, t.env());
    let warnings = legacy_warnings(&changed);
    assert_eq!(warnings.len(), 1, "{changed:?}");
    assert!(warnings[0].text.contains(&first.display().to_string()));
    assert!(warnings[0].text.contains(&second.display().to_string()));
}

#[test]
fn given_opencode_config_dir_pointing_at_a_profile_then_its_legacy_file_is_detected() {
    let t = Tree::new();
    let profile = t.mkdir("x/profiles/work");
    let file = t.write("x/profiles/work/oh-my-openagent.json", "{}");
    let mut env = t.env();
    env.insert(
        "OPENCODE_CONFIG_DIR".into(),
        profile.to_string_lossy().into_owned(),
    );
    let start = notices(&t.home, env);
    let warnings = legacy_warnings(&start);
    assert_eq!(warnings.len(), 1, "{start:?}");
    assert!(warnings[0].text.contains(&file.display().to_string()));
}

#[test]
fn given_a_profiles_subdirectory_or_a_project_dot_opencode_then_both_are_detected() {
    let t = Tree::new();
    let in_profile = t.write(
        "home/.config/opencode/profiles/team/oh-my-opencode.jsonc",
        "{}",
    );
    let in_project = t.write("home/repo/.opencode/oh-my-openagent.jsonc", "{}");
    let cwd = t.mkdir("home/repo/src");
    let start = notices(&cwd, t.env());
    let warnings = legacy_warnings(&start);
    assert_eq!(warnings.len(), 1, "{start:?}");
    assert!(warnings[0].text.contains(&in_profile.display().to_string()));
    assert!(warnings[0].text.contains(&in_project.display().to_string()));
}

#[test]
fn given_the_opencode_desktop_app_config_dirs_then_their_legacy_files_are_detected() {
    let t = Tree::new();
    let linux = t.write("home/.config/ai.opencode.desktop/oh-my-opencode.json", "{}");
    let mac = t.write(
        "home/Library/Application Support/ai.opencode.desktop/oh-my-openagent.jsonc",
        "{}",
    );
    let roaming = t.mkdir("roaming");
    let windows = t.write("roaming/ai.opencode.desktop/oh-my-openagent.json", "{}");
    let mut env = t.env();
    env.insert("APPDATA".into(), roaming.to_string_lossy().into_owned());
    let start = notices(&t.home, env);
    let warnings = legacy_warnings(&start);
    assert_eq!(warnings.len(), 1, "{start:?}");
    for file in [linux, mac, windows] {
        assert!(
            warnings[0].text.contains(&file.display().to_string()),
            "{file:?} missing from {}",
            warnings[0].text
        );
    }
}

#[test]
fn given_no_legacy_files_then_nothing_is_reported_and_the_user_config_is_untouched() {
    let t = Tree::new();
    let start = notices(&t.home, t.env());
    assert!(legacy_warnings(&start).is_empty(), "{start:?}");
    assert!(!t.home.join(".omo/omo.jsonc").exists());
}

#[test]
fn given_devin_selectors_then_one_warning_names_each_unserved_lane_with_its_path() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{
            "categories": {
                "review": {"models": ["x/y", "Devin/swe-2-mini"]},
                "quick": {"model": "devin/swe-2-medium(high)", "fallback_models": ["openrouter/swe-2-mini"]}
            },
            "agents": {
                "helper": {"model": "DEVIN/swe-2-lite:max", "fallback_models": ["devin/swe-2-max"]}
            }
        }"#,
    );
    let start = notices(&t.home, t.env());
    let devin: Vec<&StartupNotice> = start
        .iter()
        .filter(|n| n.level == NoticeLevel::Warning && n.text.contains("Devin serves"))
        .collect();
    assert_eq!(devin.len(), 1, "{start:?}");
    let text = &devin[0].text;
    assert!(
        text.contains("Devin/swe-2-mini (categories.review.models[1])"),
        "{text}"
    );
    assert!(
        text.contains("DEVIN/swe-2-lite:max (agents.helper.model)"),
        "{text}"
    );
    for lane in ["swe-2-medium", "swe-2-high", "swe-2-max"] {
        assert!(text.contains(lane), "{text}");
    }
    assert!(!text.contains("swe-2-medium(high)"), "{text}");
    assert!(!text.contains("openrouter"), "{text}");
    assert!(!text.contains("devin/swe-2-max"), "{text}");
}

#[test]
fn devin_predicate_matches_only_unserved_swe_2_lanes() {
    assert!(is_unserved_devin_lane("Devin/swe-2-mini"));
    assert!(is_unserved_devin_lane("devin/SWE-2-lite(max)"));
    assert!(!is_unserved_devin_lane("devin/swe-2-medium(high)"));
    assert!(!is_unserved_devin_lane("devin/swe-2-high:xhigh"));
    assert!(!is_unserved_devin_lane("devin/other-model"));
    assert!(!is_unserved_devin_lane("openrouter/swe-2-mini"));
    assert!(!is_unserved_devin_lane("swe-2-mini"));
}
