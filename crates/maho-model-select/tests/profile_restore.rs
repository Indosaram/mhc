//! Restored built-in lanes and the `models.json` provider fallback (spec
//! profile-config-onboarding §1 D1 and §2 D2).

use maho_model_select::ext::{APPLIED_TYPE, report_for};
use maho_model_select::*;
use serde_json::json;
use std::path::Path;

fn list(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn models_json(dir: &Path, text: &str) -> Vec<DeclaredProvider> {
    std::fs::write(dir.join("models.json"), text).expect("write models.json");
    declared_providers(dir)
}

fn gateway_declaring(ids: &[&str]) -> (tempfile::TempDir, Vec<DeclaredProvider>) {
    let dir = tempfile::tempdir().expect("agent dir");
    let models: Vec<_> = ids.iter().map(|id| json!({"id": id})).collect();
    let text = json!({"providers": {"gw": {"baseUrl": "https://gw.invalid", "models": models}}})
        .to_string();
    let declared = models_json(dir.path(), &text);
    (dir, declared)
}

fn resolved(
    profile: &str,
    provider: &str,
    model_id: &str,
    reasoning: &str,
    skipped: &[&str],
) -> ProfileResolution {
    ProfileResolution::Resolved {
        profile: profile.into(),
        provider: provider.into(),
        model_id: model_id.into(),
        reasoning: Some(reasoning.into()),
        skipped: list(skipped),
        pinned: false,
    }
}

fn resolve(active: &str, available: &[&str], declared: &[DeclaredProvider]) -> ProfileResolution {
    resolve_profile(
        &merge_profiles(None),
        active,
        &list(available),
        &Exclusions::default(),
        declared,
    )
}

// ---- D1: declared providers --------------------------------------------------------------

#[test]
fn given_a_gateway_declaring_the_model_when_daily_normal_resolves_then_the_gateway_serves_it() {
    let (_dir, declared) = gateway_declaring(&["claude-opus-5-5"]);
    assert_eq!(
        resolve("daily-normal", &["gw/claude-opus-5-5"], &declared),
        resolved("daily-normal", "gw", "claude-opus-5-5", "medium", &[])
    );
}

#[test]
fn given_a_gateway_not_declaring_the_id_when_resolving_then_its_catalog_is_not_used() {
    let (_dir, declared) = gateway_declaring(&["glm-5.3"]);
    let result = resolve("daily-normal", &["gw/claude-opus-5-5"], &declared);
    assert!(
        matches!(result, ProfileResolution::Unavailable { .. }),
        "{result:?}"
    );
}

#[test]
fn given_a_listed_and_a_declared_provider_when_resolving_then_the_listed_provider_wins() {
    let (_dir, declared) = gateway_declaring(&["claude-opus-5-5"]);
    assert_eq!(
        resolve(
            "daily-normal",
            &["gw/claude-opus-5-5", "anthropic/claude-opus-5-5"],
            &declared
        ),
        resolved(
            "daily-normal",
            "anthropic",
            "claude-opus-5-5",
            "medium",
            &[]
        )
    );
}

#[test]
fn given_two_declaring_providers_when_resolving_then_the_first_in_the_file_wins() {
    let dir = tempfile::tempdir().expect("agent dir");
    let declared = models_json(
        dir.path(),
        r#"{
            // JSONC: comments and trailing commas are allowed
            "providers": {
                "zeta": {"models": [{"id": "claude-opus-5-5"},]},
                "alpha": {"models": [{"id": "claude-opus-5-5"}]},
            },
        }"#,
    );
    assert_eq!(
        declared
            .iter()
            .map(|d| d.provider.as_str())
            .collect::<Vec<_>>(),
        ["zeta", "alpha"]
    );
    assert_eq!(
        resolve(
            "daily-normal",
            &["alpha/claude-opus-5-5", "zeta/claude-opus-5-5"],
            &declared
        ),
        resolved("daily-normal", "zeta", "claude-opus-5-5", "medium", &[])
    );
}

#[test]
fn given_an_entry_without_models_then_it_is_not_a_declared_provider() {
    let dir = tempfile::tempdir().expect("agent dir");
    let declared = models_json(
        dir.path(),
        r#"{"providers": {"anthropic": {"baseUrl": "https://proxy.invalid"},
                          "gw": {"models": [{"name": "no id"}, {"id": ""}, {"id": "glm-5.3"}]}}}"#,
    );
    assert_eq!(
        declared,
        vec![DeclaredProvider {
            provider: "gw".into(),
            models: list(&["glm-5.3"]),
        }]
    );
}

#[test]
fn given_an_unparsable_models_json_when_resolving_then_the_result_equals_no_file() {
    let dir = tempfile::tempdir().expect("agent dir");
    assert!(declared_providers(dir.path()).is_empty());
    let declared = models_json(dir.path(), "{ \"providers\": ");
    assert!(declared.is_empty());
    let not_object = models_json(dir.path(), r#"{"providers": ["gw"]}"#);
    assert!(not_object.is_empty());
    assert_eq!(
        resolve("daily-normal", &["gw/claude-opus-5-5"], &declared),
        resolve("daily-normal", &["gw/claude-opus-5-5"], &[])
    );
}

#[test]
fn given_a_user_profile_when_only_a_declared_provider_serves_it_then_it_is_unavailable() {
    let (_dir, declared) = gateway_declaring(&["claude-opus-5-5"]);
    let profiles = merge_profiles(Some(
        &json!({"p": {"models": ["anthropic/claude-opus-5-5"]}}),
    ));
    let result = resolve_profile(
        &profiles,
        "p",
        &list(&["gw/claude-opus-5-5"]),
        &Exclusions::default(),
        &declared,
    );
    assert!(
        matches!(result, ProfileResolution::Unavailable { .. }),
        "{result:?}"
    );
}

#[test]
fn given_a_pin_when_only_a_declared_provider_serves_it_then_it_is_unavailable() {
    let (_dir, declared) = gateway_declaring(&["claude-opus-5-5"]);
    let result = resolve(
        "anthropic/claude-opus-5-5",
        &["gw/claude-opus-5-5"],
        &declared,
    );
    assert!(
        matches!(result, ProfileResolution::Unavailable { .. }),
        "{result:?}"
    );
}

#[test]
fn given_rung_one_via_a_declared_provider_when_rung_two_is_listed_then_rung_one_wins() {
    let (_dir, declared) = gateway_declaring(&["claude-opus-5-5"]);
    assert_eq!(
        resolve(
            "daily-normal",
            &["anthropic/claude-fable-5-2", "gw/claude-opus-5-5"],
            &declared
        ),
        resolved("daily-normal", "gw", "claude-opus-5-5", "medium", &[])
    );
}

#[test]
fn given_the_declared_candidate_excluded_by_the_probe_then_the_next_rung_resolves() {
    let (_dir, declared) = gateway_declaring(&["claude-opus-5-5"]);
    let mut exclusions = Exclusions::default();
    exclusions.models.insert("gw/claude-opus-5-5".into());
    let result = resolve_profile(
        &merge_profiles(None),
        "daily-normal",
        &list(&["gw/claude-opus-5-5", "anthropic/claude-fable-5-2"]),
        &exclusions,
        &declared,
    );
    assert_eq!(
        result,
        resolved(
            "daily-normal",
            "anthropic",
            "claude-fable-5-2",
            "medium",
            &["anthropic-subscription/claude-opus-5-5"]
        )
    );
}

#[test]
fn given_a_declared_gateway_when_the_default_lanes_resolve_then_it_is_used() {
    let (_dir, declared) = gateway_declaring(&["claude-opus-5-5"]);
    let result = resolve_default(
        &merge_profiles(None),
        &list(&["gw/claude-opus-5-5"]),
        &Exclusions::default(),
        &declared,
    );
    assert_eq!(
        result,
        resolved("daily-normal", "gw", "claude-opus-5-5", "medium", &[])
    );
}

// ---- D2: lane table ------------------------------------------------------------------------

type Lane = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    bool,
    Vec<(&'static str, &'static str)>,
);

fn expected_lanes() -> Vec<Lane> {
    vec![
        (
            "daily-normal",
            "Daily \u{00b7} Normal",
            "daily",
            "normal",
            false,
            vec![
                ("anthropic-subscription/claude-opus-5-5", "medium"),
                ("anthropic-subscription/claude-fable-5-2", "medium"),
                ("kimi-coding/kimi-k3.1-pro", "max"),
                ("zai-coding-plan/glm-5.3", "max"),
            ],
        ),
        (
            "daily-heavy",
            "Daily \u{00b7} Heavy",
            "daily",
            "heavy",
            false,
            vec![
                ("anthropic-subscription/claude-fable-5-2", "high"),
                ("anthropic-subscription/claude-fable-5-1", "xhigh"),
                ("anthropic-subscription/claude-opus-5-5", "high"),
            ],
        ),
        (
            "geeky-normal",
            "Obsessive \u{00b7} Normal",
            "geeky",
            "normal",
            true,
            vec![
                ("chatgpt-subscription/gpt-6.2-astra", "medium"),
                ("chatgpt-subscription/gpt-6-astra", "medium"),
                ("chatgpt-subscription/gpt-6.2-sol-fast", "medium"),
                ("chatgpt-subscription/gpt-6.2-sol", "medium"),
                ("chatgpt-subscription/gpt-6.1-sol-fast", "medium"),
                ("chatgpt-subscription/gpt-6.1-sol", "medium"),
                ("chatgpt-subscription/gpt-5.6-sol", "medium"),
            ],
        ),
        (
            "geeky-heavy",
            "Obsessive \u{00b7} Heavy",
            "geeky",
            "heavy",
            true,
            vec![
                ("chatgpt-subscription/gpt-6.2-astra", "high"),
                ("chatgpt-subscription/gpt-6-astra", "high"),
                ("chatgpt-subscription/gpt-6.1-sol", "high"),
            ],
        ),
    ]
}

#[test]
fn given_no_user_config_when_listing_builtins_then_they_equal_the_lane_table() {
    let profiles = builtin_profiles();
    assert_eq!(profiles.len(), 4);
    for (profile, (id, display, family, tier, caution, rungs)) in
        profiles.iter().zip(expected_lanes())
    {
        assert_eq!(profile.id, id);
        assert_eq!(profile.display_name, display);
        assert_eq!(profile.family.as_deref(), Some(family));
        assert_eq!(profile.tier.as_deref(), Some(tier));
        assert_eq!(profile.caution.is_some(), caution, "{id}");
        assert!(!profile.user_defined);
        let actual: Vec<(String, Option<String>)> = profile
            .rungs
            .iter()
            .map(|r| (r.label(), r.reasoning.clone()))
            .collect();
        let wanted: Vec<(String, Option<String>)> = rungs
            .iter()
            .map(|(label, level)| ((*label).to_owned(), Some((*level).to_owned())))
            .collect();
        assert_eq!(actual, wanted, "{id}");
    }
    let caution = profiles[2].caution.as_deref().expect("caution");
    assert!(!caution.contains('\n'));
    assert_eq!(profiles[3].caution.as_deref(), Some(caution));
}

#[test]
fn given_the_rung_groups_then_copilot_never_serves_gpt_6_2_and_sol_is_two_providers() {
    let profiles = builtin_profiles();
    for rung in &profiles[2].rungs {
        if rung.model == "gpt-6.2-astra" {
            assert_eq!(
                rung.providers,
                list(&["chatgpt-subscription", "openai", "opencode"])
            );
        }
        if rung.model.contains("-sol") && rung.model != "gpt-5.6-sol" {
            assert_eq!(rung.providers, list(&["chatgpt-subscription", "openai"]));
        }
    }
}

#[test]
fn given_the_release_flag_when_building_then_the_gated_rung_leads_daily_heavy() {
    let off = build_builtin_profiles(false, &mut |_: &str| {});
    let heavy = &off.profiles[1];
    assert_eq!(heavy.rungs[0].model, "claude-fable-5-2");
    assert_eq!(heavy.rungs[0].reasoning.as_deref(), Some("high"));
    let on = build_builtin_profiles(true, &mut |_: &str| {});
    let heavy = &on.profiles[1];
    assert!(is_launch_gated(&heavy.rungs[0].model));
    assert_eq!(heavy.rungs[0].reasoning.as_deref(), Some("xhigh"));
    assert_eq!(heavy.rungs[1].model, "claude-fable-5-2");
}

#[test]
fn given_only_gpt_6_2_astra_when_geeky_normal_resolves_then_it_is_chosen() {
    assert_eq!(
        resolve("geeky-normal", &["openai/gpt-6.2-astra"], &[]),
        resolved("geeky-normal", "openai", "gpt-6.2-astra", "medium", &[])
    );
}

#[test]
fn given_copilot_serving_both_astras_when_geeky_normal_resolves_then_6_2_is_not_taken() {
    let result = resolve(
        "geeky-normal",
        &["github-copilot/gpt-6-astra", "github-copilot/gpt-6.2-astra"],
        &[],
    );
    assert_eq!(
        result,
        resolved(
            "geeky-normal",
            "github-copilot",
            "gpt-6-astra",
            "medium",
            &["chatgpt-subscription/gpt-6.2-astra"]
        )
    );
}

#[test]
fn given_only_a_sol_tier_when_geeky_normal_resolves_then_that_exact_id_is_chosen() {
    let fast = resolve("geeky-normal", &["openai/gpt-6.2-sol-fast"], &[]);
    assert!(
        matches!(&fast, ProfileResolution::Resolved { model_id, .. } if model_id == "gpt-6.2-sol-fast"),
        "{fast:?}"
    );
    let plain = resolve("geeky-normal", &["openai/gpt-6.2-sol"], &[]);
    assert!(
        matches!(&plain, ProfileResolution::Resolved { model_id, .. } if model_id == "gpt-6.2-sol"),
        "{plain:?}"
    );
}

#[test]
fn given_only_fable_5_2_when_daily_normal_resolves_then_it_is_chosen_at_medium() {
    assert_eq!(
        resolve("daily-normal", &["anthropic/claude-fable-5-2"], &[]),
        resolved(
            "daily-normal",
            "anthropic",
            "claude-fable-5-2",
            "medium",
            &["anthropic-subscription/claude-opus-5-5"]
        )
    );
}

#[test]
fn given_a_user_overlay_then_display_name_and_caution_follow_the_merge_rule() {
    let inherited = merge_profiles(Some(
        &json!({"geeky-normal": {"models": ["openai/gpt-6-astra"]}}),
    ));
    assert_eq!(inherited[2].display_name, "Obsessive \u{00b7} Normal");
    assert_eq!(inherited[2].caution.as_deref(), Some(OBSESSIVE_CAUTION));
    let replaced = merge_profiles(Some(&json!({"geeky-normal": {
        "models": ["openai/gpt-6-astra"],
        "caution": "Use for one focused task only."
    }})));
    assert_eq!(
        replaced[2].caution.as_deref(),
        Some("Use for one focused task only.")
    );
    let fresh = merge_profiles(Some(&json!({"mine": {"models": ["a/b"]}})));
    assert_eq!(fresh.last().expect("mine").caution, None);
}

#[test]
fn given_a_resolved_obsessive_lane_then_the_applied_text_names_the_label_and_caution() {
    let profiles = merge_profiles(None);
    let geeky = resolved("geeky-normal", "openai", "gpt-6.2-astra", "medium", &[]);
    let report = report_for(&geeky, &profiles, &[], false, false);
    assert_eq!(report.custom_type, APPLIED_TYPE);
    assert!(
        report
            .text
            .contains("geeky-normal (Obsessive \u{00b7} Normal)"),
        "{}",
        report.text
    );
    assert!(
        report.text.contains(&format!("**{OBSESSIVE_CAUTION}**")),
        "{}",
        report.text
    );
    assert_eq!(report.details["caution"], json!(OBSESSIVE_CAUTION));

    let daily = resolved(
        "daily-normal",
        "anthropic",
        "claude-opus-5-5",
        "medium",
        &[],
    );
    let report = report_for(&daily, &profiles, &[], false, false);
    assert!(!report.text.contains(OBSESSIVE_CAUTION), "{}", report.text);
    assert_eq!(report.details["caution"], json!(null));
}
