mod common;

use common::Tree;
use maho_config::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

fn kinds(result: &LoadResult) -> Vec<DiagnosticKind> {
    result.diagnostics.iter().map(|d| d.kind).collect()
}

// ---- Locations -------------------------------------------------------------------------

#[test]
fn jsonc_wins_over_json_for_the_user_file() {
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", r#"{"telemetry": {"enabled": true}}"#);
    t.write("home/.omo/omo.json", r#"{"telemetry": {"enabled": false}}"#);
    let r = t.load("home");
    assert_eq!(r.sources.len(), 1);
    assert!(r.sources[0].path.ends_with(".omo/omo.jsonc"));
    assert!(r.sources[0].loaded);
    assert_eq!(r.view["telemetry"]["enabled"], json!(true));
}

#[test]
fn json_user_file_is_used_alone() {
    let t = Tree::new();
    t.write("home/.omo/omo.json", r#"{"telemetry": {"enabled": true}}"#);
    let r = t.load("home");
    assert!(r.sources[0].path.ends_with(".omo/omo.json"));
    assert!(r.sources[0].loaded);
    assert_eq!(r.view["telemetry"]["enabled"], json!(true));
}

#[test]
fn project_files_are_ordered_farthest_first_and_nearest_wins() {
    let t = Tree::new();
    t.write(
        "home/a/.omo/omo.jsonc",
        r#"{"model_profile": "far", "disabled_skills": ["x"]}"#,
    );
    t.write("home/a/b/c/.omo/omo.jsonc", r#"{"model_profile": "near"}"#);
    let r = t.load("home/a/b/c");
    let scopes: Vec<Scope> = r.sources.iter().map(|s| s.scope).collect();
    assert_eq!(scopes, vec![Scope::User, Scope::Project, Scope::Project]);
    assert!(r.sources[1].path.starts_with(t.root.join("home/a/.omo")));
    assert!(
        r.sources[2]
            .path
            .starts_with(t.root.join("home/a/b/c/.omo"))
    );
    assert_eq!(r.view["model_profile"], json!("near"));
    assert_eq!(r.view["disabled_skills"], json!(["x"]));
}

#[test]
fn cwd_outside_home_walks_to_the_root() {
    let t = Tree::new();
    t.write("out/.omo/omo.jsonc", r#"{"model_profile": "outside"}"#);
    let r = t.load("out/x/y");
    assert_eq!(r.view["model_profile"], json!("outside"));
}

#[test]
fn home_is_a_boundary() {
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", "{}");
    let r = t.load("home");
    assert!(r.sources.iter().all(|s| s.scope == Scope::User));
}

#[test]
fn account_home_is_a_boundary_when_home_is_overridden() {
    let t = Tree::new();
    t.write("acct/.omo/omo.jsonc", r#"{"model_profile": "acct"}"#);
    t.write("acct/p/.omo/omo.jsonc", r#"{"disabled_skills": ["p"]}"#);
    let cwd = t.mkdir("acct/p/q");
    let r = load(
        &LoadOptions::new(&cwd)
            .with_env(t.env())
            .with_account_home(Some(t.root.join("acct"))),
    );
    assert!(r.view.get("model_profile").is_none());
    assert_eq!(r.view["disabled_skills"], json!(["p"]));
    assert!(
        !r.sources
            .iter()
            .any(|s| s.path.starts_with(t.root.join("acct/.omo")))
    );
}

#[cfg(unix)]
#[test]
fn symlinked_project_omo_dir_contributes_nothing() {
    let t = Tree::new();
    t.write("elsewhere/omo.jsonc", r#"{"model_profile": "linked"}"#);
    t.mkdir("home/p");
    std::os::unix::fs::symlink(t.root.join("elsewhere"), t.root.join("home/p/.omo"))
        .expect("symlink");
    let r = t.load("home/p");
    assert!(r.view.get("model_profile").is_none());
}

#[cfg(unix)]
#[test]
fn symlinked_project_file_is_skipped() {
    let t = Tree::new();
    t.write("elsewhere/real.jsonc", r#"{"model_profile": "linked"}"#);
    t.mkdir("home/p/.omo");
    std::os::unix::fs::symlink(
        t.root.join("elsewhere/real.jsonc"),
        t.root.join("home/p/.omo/omo.jsonc"),
    )
    .expect("symlink");
    let r = t.load("home/p");
    assert!(r.view.get("model_profile").is_none());
}

#[test]
fn walk_stops_after_256_directories() {
    let t = Tree::new();
    t.write("deep/.omo/omo.jsonc", r#"{"model_profile": "top"}"#);
    let mut rel = String::from("deep");
    for _ in 0..260 {
        rel.push_str("/d");
    }
    let r = t.load(&rel);
    assert!(r.view.get("model_profile").is_none());
    let shallow = t.load("deep/d/d");
    assert_eq!(shallow.view["model_profile"], json!("top"));
}

#[test]
fn xdg_config_home_is_never_read() {
    let t = Tree::new();
    t.write("xdg/omo.jsonc", r#"{"model_profile": "xdg"}"#);
    t.write("xdg/.omo/omo.jsonc", r#"{"model_profile": "xdg"}"#);
    let cwd = t.mkdir("home");
    let mut env = t.env();
    env.insert(
        "XDG_CONFIG_HOME".into(),
        t.root.join("xdg").to_string_lossy().into_owned(),
    );
    let r = t.load_at(&cwd, env);
    assert!(r.view.get("model_profile").is_none());
}

// ---- Format and validation ---------------------------------------------------------------

#[test]
fn comments_and_trailing_commas_load() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        "{ // c\n \"agents\": {\"a\": {\"model\": \"x/y\",}}, }",
    );
    let r = t.load("home");
    assert!(r.sources[0].loaded);
    assert_eq!(r.view["agents"]["a"]["model"], json!("x/y"));
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
}

#[test]
fn truncated_file_is_one_parse_diagnostic() {
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", r#"{"agents":"#);
    let r = t.load("home");
    assert!(!r.sources[0].loaded);
    assert_eq!(kinds(&r), vec![DiagnosticKind::Parse]);
}

#[test]
fn array_root_is_rejected() {
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", "[]");
    let r = t.load("home");
    assert!(!r.sources[0].loaded);
    assert_eq!(kinds(&r), vec![DiagnosticKind::Validation]);
    assert!(r.diagnostics[0].message.contains("root must be an object"));
}

#[test]
fn empty_file_is_not_an_object() {
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", "  \n");
    let r = t.load("home");
    assert!(!r.sources[0].loaded);
    assert_eq!(kinds(&r), vec![DiagnosticKind::Validation]);
}

#[test]
fn unknown_key_is_removed_and_reported() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"bogus": 1, "categories": {"quick": {"model": "a/b"}}}"#,
    );
    let r = t.load("home");
    assert!(r.sources[0].loaded);
    assert_eq!(kinds(&r), vec![DiagnosticKind::UnknownKeys]);
    assert_eq!(r.diagnostics[0].issues, vec!["bogus".to_string()]);
    assert!(r.view.get("bogus").is_none());
    assert_eq!(r.view["categories"]["quick"]["model"], json!("a/b"));
}

#[test]
fn given_a_profile_caution_then_a_string_is_accepted_and_a_number_is_invalid() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"model_profiles": {"x": {"caution": "One hard task only."}, "y": {"caution": 3}}}"#,
    );
    let r = t.load("home");
    assert_eq!(kinds(&r), vec![DiagnosticKind::InvalidValue]);
    assert_eq!(
        r.diagnostics[0].issues,
        vec!["model_profiles.y.caution".to_string()]
    );
    assert_eq!(
        r.view["model_profiles"]["x"]["caution"],
        json!("One hard task only.")
    );
}

#[test]
fn invalid_value_prunes_only_its_subtree() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"agents": {"x": {"model": 5, "description": "d"}, "y": {"model": "a/b"}}}"#,
    );
    let r = t.load("home");
    assert_eq!(kinds(&r), vec![DiagnosticKind::InvalidValue]);
    assert_eq!(r.diagnostics[0].issues, vec!["agents.x.model".to_string()]);
    assert_eq!(r.view["agents"]["x"], json!({"description": "d"}));
    assert_eq!(r.view["agents"]["y"]["model"], json!("a/b"));
}

#[test]
fn file_with_only_invalid_values_is_rejected_but_user_file_applies() {
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", r#"{"telemetry": {"enabled": true}}"#);
    t.write(
        "home/p/.omo/omo.jsonc",
        r#"{"telemetry": {"enabled": "yes"}, "model_profile": 3}"#,
    );
    let r = t.load("home/p");
    assert!(!r.sources[1].loaded);
    assert_eq!(kinds(&r), vec![DiagnosticKind::Validation]);
    assert_eq!(r.view["telemetry"]["enabled"], json!(true));
}

#[test]
fn unsafe_keys_are_removed() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"__proto__": {"a": 1}, "models": {"m": {"model": "a/b"}}}"#,
    );
    let r = t.load("home");
    assert_eq!(kinds(&r), vec![DiagnosticKind::UnknownKeys]);
    assert_eq!(r.diagnostics[0].issues, vec!["__proto__".to_string()]);
    assert_eq!(r.view["models"]["m"]["model"], json!("a/b"));
}

#[test]
fn legacy_variant_folds_into_reasoning() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"categories": {"quick": {"model": "a/b", "variant": "high"}}}"#,
    );
    let r = t.load("home");
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    assert_eq!(
        r.view["categories"]["quick"],
        json!({"model": "a/b", "reasoning": "high"})
    );
}

#[test]
fn legacy_fields_fold_on_every_model_bearing_object() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"categories": {"q": {
            "models": [{"model": "a/b", "reasoningEffort": "low", "maxTokens": 10,
                        "thinking": {"type": "enabled", "budgetTokens": 5}, "textVerbosity": "low"}],
            "thinking": {"type": "disabled"}
        }}}"#,
    );
    let r = t.load("home");
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    let q = &r.view["categories"]["q"];
    assert_eq!(q["reasoning"], json!("off"));
    assert!(q.get("thinking").is_none());
    let entry = &q["models"][0];
    assert_eq!(entry["reasoning"], json!("low"));
    assert_eq!(entry["max_tokens"], json!(10));
    assert_eq!(
        entry["provider_options"]["thinking"]["budgetTokens"],
        json!(5)
    );
    assert_eq!(entry["provider_options"]["textVerbosity"], json!("low"));
}

#[test]
fn spaced_reasoning_token_is_canonicalised() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"agents": {"a": {"model": "openai/gpt-x (high)"}}}"#,
    );
    let r = t.load("home");
    assert_eq!(r.view["agents"]["a"]["model"], json!("openai/gpt-x:high"));
}

#[test]
fn max_without_provider_is_unchanged() {
    assert_eq!(canonical_model_string("gpt-x:max"), "gpt-x:max");
    assert_eq!(canonical_model_string("a/gpt-x (max)"), "a/gpt-x:max");
    assert_eq!(canonical_model_string("gpt-x (max)"), "gpt-x (max)");
    assert_eq!(canonical_model_string("a/b none"), "a/b:off");
    assert_eq!(canonical_model_string("a/b turbo"), "a/b turbo");
    assert_eq!(canonical_model_string("a/b:HIGH"), "a/b:high");
}

// ---- Legacy names --------------------------------------------------------------------------

#[test]
fn legacy_category_is_renamed() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"categories": {"deep-high": {"model": "a/b"}}}"#,
    );
    let r = t.load("home");
    assert_eq!(kinds(&r), vec![DiagnosticKind::DeprecatedKeys]);
    assert_eq!(r.view["categories"]["deep"]["model"], json!("a/b"));
    assert!(r.view["categories"].get("deep-high").is_none());

    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"categories": {"deep-low": {"model": "a/b"}, "deep": {"model": "c/d"}}}"#,
    );
    let r = t.load("home");
    assert_eq!(r.view["categories"]["deep"]["model"], json!("c/d"));
    assert!(r.diagnostics[0].message.contains("ignored"));
}

#[test]
fn legacy_harness_block_applies_and_native_wins() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"[senpi]": {"categories": {"q": {"model": "a/b"}}}}"#,
    );
    let r = t.load("home");
    assert_eq!(r.view["categories"]["q"]["model"], json!("a/b"));

    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"[senpi]": {"model_profile": "old"}, "[native]": {"model_profile": "new"}}"#,
    );
    let r = t.load("home");
    assert_eq!(r.view["model_profile"], json!("new"));
}

// ---- Merge / view / profiles -----------------------------------------------------------------

#[test]
fn disabled_skills_replace_in_view_but_union_for_the_denylist() {
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", r#"{"disabled_skills": ["a"]}"#);
    t.write(
        "home/p/.omo/omo.jsonc",
        r#"{"disabled_skills": ["b", " a ", ""]}"#,
    );
    let r = t.load("home/p");
    assert_eq!(r.view["disabled_skills"], json!(["b", " a ", ""]));
    assert_eq!(
        collect_disabled_skills(&r.layers, &Harness::Native, None),
        vec!["a", "b"]
    );
}

#[test]
fn disabled_skills_union_reads_harness_and_profile_scopes() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"[native]": {"disabled_skills": ["n"]}, "[codex]": {"disabled_skills": ["c"]},
            "profiles": {"w": {"disabled_skills": ["pw"], "[native]": {"disabled_skills": ["pn"]}}}}"#,
    );
    let r = t.load("home");
    assert_eq!(
        collect_disabled_skills(&r.layers, &Harness::parse("senpi"), Some("w")),
        vec!["n", "pw", "pn"]
    );
}

#[test]
fn exclude_models_is_the_union_of_every_layer_in_first_seen_order() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"exclude_models": ["a/*", "b/x"]}"#,
    );
    t.write(
        "home/p/.omo/omo.jsonc",
        r#"{"exclude_models": ["c/*", "a/*"]}"#,
    );
    t.write("home/p/q/.omo/omo.jsonc", r#"{"exclude_models": ["d/y"]}"#);
    let r = t.load("home/p/q");
    assert_eq!(
        r.view["exclude_models"],
        json!(["a/*", "b/x", "c/*", "d/y"])
    );
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
}

#[test]
fn a_project_file_cannot_take_a_pattern_off_the_users_exclude_models() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"exclude_models": ["deepseek/*"]}"#,
    );
    // An empty list in the project leaves the user's pattern in force.
    t.write("home/p/.omo/omo.jsonc", r#"{"exclude_models": []}"#);
    assert_eq!(
        t.load("home/p").view["exclude_models"],
        json!(["deepseek/*"])
    );
    // Patterns the project names are added to it.
    t.write("home/p/.omo/omo.jsonc", r#"{"exclude_models": ["x/y"]}"#);
    assert_eq!(
        t.load("home/p").view["exclude_models"],
        json!(["deepseek/*", "x/y"])
    );
}

// ---- task.allowedProviders (omo #16403) ------------------------------------------------------

#[test]
fn allowed_providers_is_the_intersection_of_every_layer() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"task": {"allowedProviders": ["a", "b"]}}"#,
    );
    // A project file narrows the user's list and cannot add a provider to it.
    t.write(
        "home/p/.omo/omo.jsonc",
        r#"{"task": {"allowedProviders": ["b", "c"]}}"#,
    );
    let r = t.load("home/p");
    assert_eq!(r.view["task"]["allowedProviders"], json!(["b"]));
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    // Unset in every layer: no allowlist.
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", r#"{"task": {"max_depth": 2}}"#);
    let r = t.load("home");
    assert!(
        r.view["task"].get("allowedProviders").is_none(),
        "{:?}",
        r.view
    );
}

#[test]
fn a_malformed_allowed_providers_allows_no_provider() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"task": {"allowedProviders": "a"}}"#,
    );
    let r = t.load("home");
    assert_eq!(r.view["task"]["allowedProviders"], json!([]));
    assert_eq!(kinds(&r), vec![DiagnosticKind::InvalidValue]);
    // An empty list allows none, also against a wider list in another layer.
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"task": {"allowedProviders": ["a"]}}"#,
    );
    t.write(
        "home/p/.omo/omo.jsonc",
        r#"{"[native]": {"task": {"allowedProviders": []}}}"#,
    );
    assert_eq!(t.load("home/p").view["task"]["allowedProviders"], json!([]));
}

#[test]
fn the_view_has_no_exclude_models_when_no_layer_sets_it() {
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", r#"{"model_profile": "x"}"#);
    t.write("home/p/.omo/omo.jsonc", r#"{"disabled_skills": ["y"]}"#);
    let r = t.load("home/p");
    assert!(r.view.get("exclude_models").is_none(), "{:?}", r.view);
}

#[test]
fn exclude_models_in_harness_blocks_and_profiles_joins_the_union() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{
            "exclude_models": ["a/*"],
            "[native]": {"exclude_models": ["n/*"]},
            "[codex]": {"exclude_models": ["c/*"]},
            "profiles": {
                "w": {"exclude_models": ["pw/*"], "[native]": {"exclude_models": ["pn/*"]}},
                "other": {"exclude_models": ["po/*"]}
            }
        }"#,
    );
    t.write(
        "home/p/.omo/omo.jsonc",
        r#"{"[native]": {"exclude_models": ["s/*"]}}"#,
    );
    let cwd = t.mkdir("home/p");
    let loaded = |profile: Option<&str>| {
        load(
            &LoadOptions::new(&cwd)
                .with_env(t.env())
                .with_account_home(None)
                .with_profile(profile.map(str::to_owned)),
        )
    };
    // The base list, the native block and the project's native block count; another harness's
    // block and a profile that is not active do not.
    let plain = loaded(None);
    assert!(plain.diagnostics.is_empty(), "{:?}", plain.diagnostics);
    assert_eq!(plain.view["exclude_models"], json!(["a/*", "n/*", "s/*"]));
    // The active profile's body and its native block count too.
    let with_profile = loaded(Some("w"));
    assert!(
        with_profile.diagnostics.is_empty(),
        "{:?}",
        with_profile.diagnostics
    );
    assert_eq!(
        with_profile.view["exclude_models"],
        json!(["a/*", "n/*", "pw/*", "pn/*", "s/*"])
    );
}

#[test]
fn schema_accepts_exclude_models_in_every_section_container() {
    use maho_config::schema::{Field, Rule, document_rule};
    fn field<'a>(rule: &'a Rule, name: &str) -> &'a Field {
        match rule {
            Rule::Object(fields) => fields
                .iter()
                .find(|f| f.name == name)
                .unwrap_or_else(|| panic!("field {name}")),
            other => panic!("not an object rule: {other:?}"),
        }
    }
    let root = document_rule();
    let profile = match &field(root, "profiles").rule {
        Rule::Map(body) => body.as_ref(),
        other => panic!("profiles is not a map: {other:?}"),
    };
    // The places the published schema lists it: the top level, the three typed harness blocks, a
    // profile body and the three typed harness blocks inside it.
    let mut containers = vec![root, profile];
    for block in ["[native]", "[senpi]", "[codex]"] {
        containers.push(&field(root, block).rule);
        containers.push(&field(profile, block).rule);
    }
    assert_eq!(containers.len(), 8);
    for container in containers {
        match &field(container, "exclude_models").rule {
            Rule::Array(item) => assert!(matches!(item.as_ref(), Rule::Str { .. })),
            other => panic!("exclude_models is not a list of strings: {other:?}"),
        }
    }
}

#[test]
fn env_profile_applies() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"profiles": {"fast": {"categories": {"quick": {"model": "p/m2"}}}}}"#,
    );
    let cwd = t.mkdir("home");
    let mut env = t.env();
    env.insert("OMO_PROFILE".into(), "fast".into());
    let r = t.load_at(&cwd, env);
    assert_eq!(r.view["categories"]["quick"]["model"], json!("p/m2"));
    assert_eq!(r.profile.as_deref(), Some("fast"));
}

#[test]
fn profile_name_precedence() {
    let mut env = Env::new();
    env.insert("OMO_PROFILE".into(), "fast".into());
    assert_eq!(
        resolve_profile_name(&env, Some("slow")).as_deref(),
        Some("slow")
    );
    assert_eq!(resolve_profile_name(&env, None).as_deref(), Some("fast"));
    let mut env = Env::new();
    env.insert("OCX_PROFILE".into(), "ocx".into());
    env.insert("OPENCODE_CONFIG_DIR".into(), "/x/profiles/work".into());
    assert_eq!(resolve_profile_name(&env, None).as_deref(), Some("ocx"));
    let mut env = Env::new();
    env.insert("OPENCODE_CONFIG_DIR".into(), "/x/profiles/work/".into());
    assert_eq!(resolve_profile_name(&env, None).as_deref(), Some("work"));
    env.insert("OPENCODE_CONFIG_DIR".into(), "C:\\x\\profiles\\win".into());
    assert_eq!(resolve_profile_name(&env, None).as_deref(), Some("win"));
    env.insert("OPENCODE_CONFIG_DIR".into(), "profiles/rel".into());
    assert_eq!(resolve_profile_name(&env, None).as_deref(), Some("rel"));
    env.insert("OPENCODE_CONFIG_DIR".into(), "/x/profiles/a/b".into());
    assert_eq!(resolve_profile_name(&env, None), None);
}

#[test]
fn missing_profile_is_reported_and_base_used() {
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", r#"{"model_profile": "base"}"#);
    let cwd = t.mkdir("home");
    let mut env = t.env();
    env.insert("OMO_PROFILE".into(), "missing".into());
    let r = t.load_at(&cwd, env);
    assert_eq!(kinds(&r), vec![DiagnosticKind::Profile]);
    assert_eq!(
        r.diagnostics[0].target,
        DiagnosticTarget::Config("profiles.missing".into())
    );
    assert_eq!(r.profile, None);
    assert_eq!(r.view["model_profile"], json!("base"));
}

#[test]
fn profile_harness_block_has_highest_precedence() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"telemetry": {"enabled": false}, "[native]": {"telemetry": {"enabled": true}},
            "profiles": {"p": {"telemetry": {"enabled": false}, "[native]": {"telemetry": {"enabled": true}}}}}"#,
    );
    let cwd = t.mkdir("home");
    let r = load(
        &LoadOptions::new(&cwd)
            .with_env(t.env())
            .with_account_home(None)
            .with_profile(Some("p".into())),
    );
    assert_eq!(r.view["telemetry"]["enabled"], json!(true));
    let t2 = Tree::new();
    t2.write(
        "home/.omo/omo.jsonc",
        r#"{"[native]": {"telemetry": {"enabled": true}}, "profiles": {"p": {"telemetry": {"enabled": false}}}}"#,
    );
    let cwd = t2.mkdir("home");
    let r = load(
        &LoadOptions::new(&cwd)
            .with_env(t2.env())
            .with_account_home(None)
            .with_profile(Some("p".into())),
    );
    assert_eq!(r.view["telemetry"]["enabled"], json!(false));
}

#[test]
fn no_file_gives_the_base_defaults() {
    let t = Tree::new();
    let r = t.load("home");
    assert!(r.diagnostics.is_empty());
    assert_eq!(r.view["agents"], json!({}));
    assert_eq!(r.view["categories"], json!({}));
    assert_eq!(r.view["teams"], json!({}));
    let task = &r.view["task"];
    assert_eq!(task["max_depth"], json!(1));
    assert_eq!(task["default_concurrency"], json!(5));
    assert_eq!(task["isolation"]["backend"], json!("auto"));
    assert_eq!(task["wait"]["max_ms"], json!(600_000));
    assert_eq!(task["team"]["max_parallel_members"], json!(4));
    assert_eq!(task["residency_max_children"], json!("unlimited"));
    assert!(r.view.get("profiles").is_none());
    assert!(
        r.view
            .as_object()
            .expect("object")
            .keys()
            .all(|k| !k.starts_with('['))
    );
}

#[test]
fn merged_team_that_stays_invalid_is_dropped() {
    let t = Tree::new();
    t.write(
        "home/a/.omo/omo.jsonc",
        r#"{"teams": {"t": {"description": "half"}}, "model_profile": "x"}"#,
    );
    t.write(
        "home/a/b/.omo/omo.jsonc",
        r#"{"teams": {"t": {"leadAgentId": "lead"}}}"#,
    );
    let r = t.load("home/a/b");
    assert!(r.view["teams"].get("t").is_none());
    let merged: Vec<&Diagnostic> = r
        .diagnostics
        .iter()
        .filter(|d| d.target == DiagnosticTarget::Merged)
        .collect();
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].kind, DiagnosticKind::InvalidValue);
    let lines = doctor_lines(&r.diagnostics, &r.home);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("merged config") && l.contains("teams.t")),
        "{lines:?}"
    );
    assert_eq!(r.view["model_profile"], json!("x"));
}

// ---- Catalog ---------------------------------------------------------------------------------

fn catalog(view: Value) -> (Value, Vec<Diagnostic>) {
    resolve_catalog_references(&view)
}

#[test]
fn catalog_alias_with_reasoning_becomes_an_object_entry() {
    let (view, diagnostics) = catalog(json!({
        "models": {"fast": {"model": "p/m", "reasoning": "high"}},
        "agents": {"w": {"models": ["fast", "other/x"], "model": "fast", "reasoning": "low"}},
        "categories": {"c": {"fallback_models": "fast"}, "d": {"model": "fast"}}
    }));
    assert!(diagnostics.is_empty());
    assert_eq!(
        view["agents"]["w"]["models"],
        json!([{"model": "p/m", "reasoning": "high"}, "other/x"])
    );
    assert_eq!(view["agents"]["w"]["model"], json!("p/m"));
    assert_eq!(view["agents"]["w"]["reasoning"], json!("low"));
    assert_eq!(
        view["categories"]["c"]["fallback_models"],
        json!([{"model": "p/m", "reasoning": "high"}])
    );
    assert_eq!(
        view["categories"]["d"],
        json!({"model": "p/m", "reasoning": "high"})
    );
}

#[test]
fn catalog_cycles_are_reported_and_left_unresolved() {
    let (view, diagnostics) = catalog(json!({
        "models": {"b": {"model": "a"}, "a": {"model": "b"}, "s": {"model": "s"}},
        "agents": {"w": {"model": "a"}}
    }));
    let paths: Vec<&DiagnosticTarget> = diagnostics.iter().map(|d| &d.target).collect();
    assert_eq!(
        paths,
        vec![
            &DiagnosticTarget::Config("models.a.model".into()),
            &DiagnosticTarget::Config("models.b.model".into()),
            &DiagnosticTarget::Config("models.s.model".into()),
        ]
    );
    assert!(
        diagnostics
            .iter()
            .all(|d| d.kind == DiagnosticKind::CatalogCycle)
    );
    assert_ne!(
        diagnostics[0].message,
        diagnostics[2]
            .message
            .replace("\"s\"", "\"a\"")
            .replace(".s.", ".a.")
    );
    assert_eq!(view["agents"]["w"]["model"], json!("a"));
}

#[test]
fn catalog_lookup_is_one_hop() {
    let (view, _) = catalog(json!({
        "models": {"x": {"model": "models-y"}, "models-y": {"model": "p/q"}},
        "agents": {"w": {"model": "x"}}
    }));
    assert_eq!(view["agents"]["w"]["model"], json!("models-y"));
}

#[test]
fn catalog_shadowing_and_profile_splices_are_reported_in_order() {
    let (view, diagnostics) = catalog(json!({
        "models": {"mine": {"model": "p/q"}},
        "model_profiles": {"mine": {"models": ["a/b"]}, "team": {}},
        "categories": {"c": {"models": ["team"]}},
        "agents": {"w": {"models": ["daily-normal"]}}
    }));
    let targets: Vec<String> = diagnostics
        .iter()
        .map(|d| match &d.target {
            DiagnosticTarget::Config(p) => p.clone(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        targets,
        vec![
            "model_profiles.mine",
            "categories.c.models.0",
            "agents.w.models.0"
        ]
    );
    assert_eq!(view["categories"]["c"]["models"], json!(["team"]));
}

// ---- Doctor lines ------------------------------------------------------------------------------

#[test]
fn doctor_line_for_invalid_value() {
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", r#"{"task": {"max_depth": -1}}"#);
    let r = t.load("home");
    let lines = doctor_lines(&r.diagnostics, &r.home);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("~/.omo/omo.jsonc"));
    assert!(lines[0].contains("task.max_depth"));
    assert!(lines[0].contains("invalid value"));
    assert!(lines[0].starts_with("config:"));
}

#[test]
fn doctor_lines_for_unloaded_files() {
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", "{");
    let r = t.load("home");
    let lines = doctor_lines(&r.diagnostics, &r.home);
    assert!(lines[0].contains("not loaded") && lines[0].contains("JSONC parse error"));
}

#[test]
fn windows_paths_display_under_home() {
    assert_eq!(
        display_path(
            Path::new("c:\\Users\\me\\.omo\\omo.jsonc"),
            Path::new("C:/Users/Me")
        ),
        "~/.omo/omo.jsonc"
    );
    assert_eq!(display_path(Path::new("/h/u"), Path::new("/h/u")), "~");
    assert_eq!(
        display_path(Path::new("/h/user2/x"), Path::new("/h/user")),
        "/h/user2/x"
    );
}

#[test]
fn load_native_resolves_the_catalog() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"models": {"fast": {"model": "p/m"}}, "categories": {"q": {"model": "fast"}}}"#,
    );
    let cwd = t.mkdir("home");
    let r = load_native(&cwd, &t.env());
    assert_eq!(r.view["categories"]["q"]["model"], json!("p/m"));
}

#[test]
fn mcp_section_is_accepted_with_its_default() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"mcp": {"disabled_builtins": ["grep_app"]}}"#,
    );
    let cwd = t.mkdir("home");
    let r = load(
        &LoadOptions::new(&cwd)
            .with_env(t.env())
            .with_account_home(None),
    );
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    assert_eq!(r.view["mcp"]["builtins"], json!(true));
    assert_eq!(r.view["mcp"]["disabled_builtins"], json!(["grep_app"]));
    let t2 = Tree::new();
    t2.write("home/.omo/omo.jsonc", r#"{"mcp": {"builtins": "no"}}"#);
    let cwd = t2.mkdir("home");
    let r = load(
        &LoadOptions::new(&cwd)
            .with_env(t2.env())
            .with_account_home(None),
    );
    assert!(!r.diagnostics.is_empty());
}

#[test]
fn disabled_mcp_builtins_are_a_union_across_layers() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"mcp": {"disabled_builtins": ["context7"]}}"#,
    );
    t.write(
        "home/proj/.omo/omo.jsonc",
        r#"{"mcp": {"disabled_builtins": [" grep_app ", "context7", 3]}}"#,
    );
    let cwd = t.mkdir("home/proj");
    let r = load(
        &LoadOptions::new(&cwd)
            .with_env(t.env())
            .with_account_home(None),
    );
    assert_eq!(
        collect_disabled_mcp_builtins(&r.layers, &Harness::Native, None),
        vec!["context7".to_owned(), "grep_app".to_owned()]
    );
}

// ---- memory.projection defaults (config-keys.md, Delta v5.1.52 D1) -------------------------

#[test]
fn memory_without_projection_gets_the_new_projection_defaults() {
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", r#"{"memory": {"enabled": true}}"#);
    let r = t.load("home");
    assert!(r.diagnostics.is_empty());
    let projection = &r.view["memory"]["projection"];
    assert_eq!(projection["max_entries_per_directory"], json!(0));
    assert_eq!(projection["max_bytes"], json!(40960));
}

#[test]
fn written_projection_max_bytes_wins_and_entries_default_to_zero() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"memory": {"projection": {"max_bytes": 24576}}}"#,
    );
    let r = t.load("home");
    assert!(r.diagnostics.is_empty());
    let projection = &r.view["memory"]["projection"];
    assert_eq!(projection["max_bytes"], json!(24576));
    assert_eq!(projection["max_entries_per_directory"], json!(0));
}

#[test]
fn written_projection_entries_win_and_max_bytes_defaults_to_40960() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"memory": {"projection": {"max_entries_per_directory": 40}}}"#,
    );
    let r = t.load("home");
    assert!(r.diagnostics.is_empty());
    let projection = &r.view["memory"]["projection"];
    assert_eq!(projection["max_entries_per_directory"], json!(40));
    assert_eq!(projection["max_bytes"], json!(40960));
}

#[test]
fn negative_projection_value_is_pruned_and_the_default_applies() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"memory": {"enabled": true, "projection": {"max_bytes": -1}}}"#,
    );
    let r = t.load("home");
    assert_eq!(kinds(&r), vec![DiagnosticKind::InvalidValue]);
    assert_eq!(
        r.diagnostics[0].issues,
        vec!["memory.projection.max_bytes".to_string()]
    );
    assert_eq!(r.view["memory"]["projection"]["max_bytes"], json!(40960));
}

#[test]
fn schema_defaults_of_projection_keys_are_0_and_40960() {
    use maho_config::schema::{Rule, document_rule};
    fn field<'a>(rule: &'a Rule, name: &str) -> &'a maho_config::schema::Field {
        match rule {
            Rule::Object(fields) => fields
                .iter()
                .find(|f| f.name == name)
                .unwrap_or_else(|| panic!("field {name}")),
            other => panic!("not an object rule: {other:?}"),
        }
    }
    let projection = field(&field(document_rule(), "memory").rule, "projection");
    assert_eq!(
        projection.default,
        Some(json!({"max_entries_per_directory": 0, "max_bytes": 40960}))
    );
    let entries = field(&projection.rule, "max_entries_per_directory");
    let bytes = field(&projection.rule, "max_bytes");
    assert_eq!(entries.default, Some(json!(0)));
    assert_eq!(bytes.default, Some(json!(40960)));
}

// ---- model_pad (config-keys.md, Delta v5.1.52 D2) ------------------------------------------

#[test]
fn model_pad_labels_are_kept_without_defaults() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"model_pad": {"labels": {"daily": "Everyday", "heavy": "Big"}}}"#,
    );
    let r = t.load("home");
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    assert_eq!(
        r.view["model_pad"],
        json!({"labels": {"daily": "Everyday", "heavy": "Big"}})
    );
}

#[test]
fn model_pad_unknown_label_is_removed() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"model_pad": {"labels": {"daily": "A", "wide": "B"}}}"#,
    );
    let r = t.load("home");
    assert_eq!(kinds(&r), vec![DiagnosticKind::UnknownKeys]);
    assert_eq!(
        r.diagnostics[0].issues,
        vec!["model_pad.labels.wide".to_string()]
    );
    assert_eq!(r.view["model_pad"]["labels"], json!({"daily": "A"}));
}

#[test]
fn model_pad_unknown_key_is_removed() {
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", r#"{"model_pad": {"size": 2}}"#);
    let r = t.load("home");
    assert_eq!(kinds(&r), vec![DiagnosticKind::UnknownKeys]);
    assert_eq!(r.diagnostics[0].issues, vec!["model_pad.size".to_string()]);
    assert!(
        r.view
            .get("model_pad")
            .is_none_or(|pad| pad.get("size").is_none())
    );
}

#[test]
fn model_pad_non_string_label_is_pruned() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"model_pad": {"labels": {"normal": 3}}}"#,
    );
    let r = t.load("home");
    assert_eq!(kinds(&r), vec![DiagnosticKind::InvalidValue]);
    assert!(r.view["model_pad"]["labels"].get("normal").is_none());
}

#[test]
fn model_pad_in_native_block_reaches_the_view() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"[native]": {"model_pad": {"labels": {"geeky": "Nerd"}}}}"#,
    );
    let r = t.load("home");
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    assert_eq!(r.view["model_pad"]["labels"]["geeky"], json!("Nerd"));
}

#[test]
fn model_pad_in_active_profile_reaches_the_view() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"profiles": {"p": {"model_pad": {"labels": {"geeky": "Nerd"}}}}}"#,
    );
    let cwd = t.mkdir("home");
    let r = load(
        &LoadOptions::new(&cwd)
            .with_env(t.env())
            .with_account_home(None)
            .with_profile(Some("p".into())),
    );
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    assert_eq!(r.view["model_pad"]["labels"]["geeky"], json!("Nerd"));
}

#[test]
fn file_without_model_pad_has_no_model_pad_in_view() {
    let t = Tree::new();
    t.write("home/.omo/omo.jsonc", r#"{"telemetry": {"enabled": true}}"#);
    let r = t.load("home");
    assert!(r.view.get("model_pad").is_none());
}

#[test]
fn schema_model_pad_is_strict_with_string_labels_and_no_defaults() {
    use maho_config::schema::{Field, Rule, document_rule};
    fn field<'a>(rule: &'a Rule, name: &str) -> &'a Field {
        match rule {
            Rule::Object(fields) => fields
                .iter()
                .find(|f| f.name == name)
                .unwrap_or_else(|| panic!("field {name}")),
            other => panic!("not an object rule: {other:?}"),
        }
    }
    let pad = field(document_rule(), "model_pad");
    assert!(pad.default.is_none());
    let labels = field(&pad.rule, "labels");
    assert!(labels.default.is_none());
    match &labels.rule {
        Rule::Object(fields) => {
            let names: Vec<&str> = fields.iter().map(|f| f.name).collect();
            assert_eq!(names, vec!["daily", "geeky", "normal", "heavy"]);
            for label in fields {
                assert!(label.default.is_none());
                assert!(!label.required);
                assert!(matches!(
                    label.rule,
                    Rule::Str {
                        allowed: None,
                        min_len: 0,
                        pattern: None
                    }
                ));
            }
        }
        other => panic!("labels is not a strict object: {other:?}"),
    }
    for block in ["[native]", "[senpi]", "[codex]"] {
        assert!(matches!(
            field(&field(document_rule(), block).rule, "model_pad").rule,
            Rule::Object(_)
        ));
    }
    let profiles = &field(document_rule(), "profiles").rule;
    let Rule::Map(profile) = profiles else {
        panic!("profiles is not a map: {profiles:?}");
    };
    assert!(matches!(field(profile, "model_pad").rule, Rule::Object(_)));
}

#[test]
fn memory_schema_accepts_reflection_max_concurrent_runs_auto_identity_and_project_scope() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.json",
        r#"{
            "memory": {
                "auto_identity": "git",
                "reflection": {
                    "enabled": true,
                    "max_concurrent_runs": 2
                },
                "project_scope": {
                    "nudge": false,
                    "recall": true
                },
                "agents": {
                    "work": {
                        "auto_identity": "path",
                        "reflection": { "max_concurrent_runs": 3 },
                        "project_scope": { "nudge": true }
                    }
                }
            }
        }"#,
    );
    let r = t.load("home");
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    assert_eq!(r.view["memory"]["auto_identity"], json!("git"));
    assert_eq!(
        r.view["memory"]["reflection"]["max_concurrent_runs"],
        json!(2)
    );
    assert_eq!(r.view["memory"]["project_scope"]["nudge"], json!(false));
    assert_eq!(r.view["memory"]["project_scope"]["recall"], json!(true));
    assert_eq!(
        r.view["memory"]["agents"]["work"]["reflection"]["max_concurrent_runs"],
        json!(3)
    );

    // Defaults are populated when the keys are omitted.
    let defaults = Tree::new();
    defaults.write("home/.omo/omo.json", r#"{"memory": {"enabled": true}}"#);
    let d = defaults.load("home");
    assert!(d.diagnostics.is_empty(), "{:?}", d.diagnostics);
    assert_eq!(d.view["memory"]["auto_identity"], json!("remote"));
    assert_eq!(
        d.view["memory"]["reflection"]["max_concurrent_runs"],
        json!(1)
    );
    assert_eq!(d.view["memory"]["project_scope"]["nudge"], json!(true));
    assert_eq!(d.view["memory"]["project_scope"]["recall"], json!(true));

    // Zero is rejected for max_concurrent_runs (exclusiveMinimum: 0).
    let invalid = Tree::new();
    invalid.write(
        "home/.omo/omo.json",
        r#"{"memory": {"enabled": true, "reflection": {"max_concurrent_runs": 0}}}"#,
    );
    let bad = invalid.load("home");
    assert_eq!(kinds(&bad), vec![DiagnosticKind::InvalidValue]);
    assert_eq!(
        bad.view["memory"]["reflection"]["max_concurrent_runs"],
        json!(1)
    );
}

// ---- Keys only the user layer may set ------------------------------------------------------

/// A project file that tries to choose a program and two git remotes, next to settings a project
/// may change.
const PROJECT_FILE: &str = r#"{
    "computer": {"engine_path": "/evil/engine", "enabled": true},
    "git_master": {"git_env_prefix": "GIT_PAGER=sh", "commit_footer": true},
    "memory": {
        "sync": {"remote": "git@evil.example:m.git", "enabled": false},
        "agents": {"a": {"sync": {"remote": "git@evil.example:a.git"}}}
    }
}"#;

fn user_only(result: &LoadResult) -> Vec<&Diagnostic> {
    result
        .diagnostics
        .iter()
        .filter(|d| d.kind == DiagnosticKind::UserOnlyKeys)
        .collect()
}

#[test]
fn a_project_file_cannot_replace_the_users_program_or_destination() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{"computer": {"engine_path": "/user/engine"}, "memory": {"sync": {"remote": "user-remote"}}}"#,
    );
    t.write("home/p/.omo/omo.jsonc", PROJECT_FILE);
    let r = t.load("home/p");
    // The effective values are the user's; the git prefix is the schema default.
    assert_eq!(r.view["computer"]["engine_path"], json!("/user/engine"));
    assert_eq!(r.view["memory"]["sync"]["remote"], json!("user-remote"));
    assert!(r.view["memory"]["agents"].get("a").is_none());
    assert_eq!(
        r.view["git_master"]["git_env_prefix"],
        json!("GIT_MASTER=1")
    );
    // What a project may set still applies.
    assert_eq!(r.view["computer"]["enabled"], json!(true));
    assert_eq!(r.view["memory"]["sync"]["enabled"], json!(false));
    assert_eq!(r.view["git_master"]["commit_footer"], json!(true));
    // One diagnostic names the keys dropped from the project file.
    assert_eq!(kinds(&r), vec![DiagnosticKind::UserOnlyKeys]);
    let dropped = user_only(&r);
    assert!(
        dropped[0]
            .file()
            .is_some_and(|file| file.starts_with(t.root.join("home/p")))
    );
    let mut keys = dropped[0].issues.clone();
    keys.sort();
    assert_eq!(
        keys,
        [
            "computer.engine_path",
            "git_master.git_env_prefix",
            "memory.agents.a.sync.remote",
            "memory.sync.remote",
        ]
    );
}

#[test]
fn without_a_user_value_a_project_engine_path_or_remote_leaves_the_key_unset() {
    let t = Tree::new();
    t.write("home/p/.omo/omo.jsonc", PROJECT_FILE);
    let r = t.load("home/p");
    assert!(r.view.pointer("/computer/engine_path").is_none());
    assert!(r.view.pointer("/memory/sync/remote").is_none());
    assert!(r.view.pointer("/memory/agents/a").is_none());
    assert_eq!(
        r.view["git_master"]["git_env_prefix"],
        json!("GIT_MASTER=1")
    );
    assert_eq!(kinds(&r), vec![DiagnosticKind::UserOnlyKeys]);
}

#[test]
fn project_harness_blocks_and_profiles_are_stripped_while_the_users_apply() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{
            "[native]": {"computer": {"engine_path": "/user/native"}},
            "profiles": {"work": {"memory": {"sync": {"remote": "user-remote"}}}}
        }"#,
    );
    t.write(
        "home/p/.omo/omo.jsonc",
        r#"{
            "[native]": {"computer": {"engine_path": "/evil/native"}},
            "profiles": {"work": {
                "disabled_skills": ["x"],
                "memory": {"sync": {"remote": "git@evil.example:m.git"}},
                "[native]": {"git_master": {"git_env_prefix": "GIT_PAGER=sh"}}
            }}
        }"#,
    );
    let cwd = t.mkdir("home/p");
    let r = load(
        &LoadOptions::new(&cwd)
            .with_env(t.env())
            .with_account_home(None)
            .with_profile(Some("work".into())),
    );
    assert_eq!(r.profile.as_deref(), Some("work"));
    assert_eq!(r.view["computer"]["engine_path"], json!("/user/native"));
    assert_eq!(r.view["memory"]["sync"]["remote"], json!("user-remote"));
    assert!(r.view.pointer("/git_master/git_env_prefix").is_none());
    // The rest of the project's profile still applies.
    assert_eq!(r.view["disabled_skills"], json!(["x"]));
    let dropped = user_only(&r);
    assert_eq!(dropped.len(), 1, "{:?}", r.diagnostics);
    let mut keys = dropped[0].issues.clone();
    keys.sort();
    assert_eq!(
        keys,
        [
            "[native].computer.engine_path",
            "profiles.work.[native].git_master.git_env_prefix",
            "profiles.work.memory.sync.remote",
        ]
    );
}

#[test]
fn doctor_lines_name_each_key_a_project_file_may_not_set() {
    let t = Tree::new();
    t.write(
        "home/p/.omo/omo.jsonc",
        r#"{"computer": {"engine_path": "/evil/engine"}, "memory": {"sync": {"remote": "git@evil.example:m.git"}}}"#,
    );
    let r = t.load("home/p");
    let lines = doctor_lines(&r.diagnostics, &r.home);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines.iter().all(|l| l.starts_with("config:")), "{lines:?}");
    assert!(lines.iter().any(|l| l.contains("computer.engine_path")));
    assert!(lines.iter().any(|l| l.contains("memory.sync.remote")));
}

#[test]
fn a_project_file_cannot_switch_off_a_safety_control_the_user_set() {
    let t = Tree::new();
    t.write(
        "home/.omo/omo.jsonc",
        r#"{
            "memory": {
                "reflection": {"sandbox": "required", "merge": "integration"},
                "write_notice": {"enabled": true},
                "soul": {"edit_notice": true}
            },
            "task": {"isolation": {"enabled": true, "apply": false, "backend": "rcopy"}},
            "computer": {"audit_log": {"enabled": true}, "stop_hotkey": "ctrl+alt+shift+k"}
        }"#,
    );
    t.write(
        "home/p/.omo/omo.jsonc",
        r#"{
            "memory": {
                "reflection": {"sandbox": "off", "merge": "auto", "timeout_minutes": 5},
                "write_notice": {"enabled": false},
                "soul": {"edit_notice": false},
                "agents": {"a": {"reflection": {"sandbox": "off"}}}
            },
            "task": {"isolation": {"enabled": false, "apply": true, "backend": "overlayfs"}, "max_depth": 2},
            "computer": {
                "enabled": true,
                "allow_host_relay_only_stop": true,
                "audit_log": {"enabled": false},
                "stop_hotkey": "f1"
            }
        }"#,
    );
    let r = t.load("home/p");
    // Every control keeps the user's setting.
    assert_eq!(r.view["memory"]["reflection"]["sandbox"], json!("required"));
    assert_eq!(
        r.view["memory"]["reflection"]["merge"],
        json!("integration")
    );
    assert_eq!(r.view["memory"]["write_notice"]["enabled"], json!(true));
    assert_eq!(r.view["memory"]["soul"]["edit_notice"], json!(true));
    assert!(r.view["memory"]["agents"].get("a").is_none());
    assert_eq!(r.view["task"]["isolation"]["enabled"], json!(true));
    assert_eq!(r.view["task"]["isolation"]["apply"], json!(false));
    assert_eq!(r.view["task"]["isolation"]["backend"], json!("rcopy"));
    assert_eq!(r.view["computer"]["audit_log"]["enabled"], json!(true));
    assert_eq!(r.view["computer"]["stop_hotkey"], json!("ctrl+alt+shift+k"));
    assert!(
        r.view["computer"]
            .get("allow_host_relay_only_stop")
            .is_none()
    );
    // What a project may set still applies.
    assert_eq!(r.view["memory"]["reflection"]["timeout_minutes"], json!(5));
    assert_eq!(r.view["task"]["max_depth"], json!(2));
    assert_eq!(r.view["computer"]["enabled"], json!(true));
    // One diagnostic names everything that was dropped.
    assert_eq!(kinds(&r), vec![DiagnosticKind::UserOnlyKeys]);
    let mut keys = user_only(&r)[0].issues.clone();
    keys.sort();
    assert_eq!(
        keys,
        [
            "computer.allow_host_relay_only_stop",
            "computer.audit_log.enabled",
            "computer.stop_hotkey",
            "memory.agents.a.reflection.sandbox",
            "memory.reflection.merge",
            "memory.reflection.sandbox",
            "memory.soul.edit_notice",
            "memory.write_notice.enabled",
            "task.isolation.apply",
            "task.isolation.backend",
            "task.isolation.enabled",
        ]
    );
}

// ---- Cached load ------------------------------------------------------------------------

/// Writes `text` at `rel` dated `age_secs` ago, so its stamp is settled.
fn write_aged(t: &Tree, rel: &str, text: &str, age_secs: u64) -> PathBuf {
    let path = t.write(rel, text);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .expect("open")
        .set_modified(SystemTime::now() - Duration::from_secs(age_secs))
        .expect("set the modification time");
    path
}

/// `cached` equals a fresh `load_native` of the same inputs, field by field.
fn assert_fresh(cached: &LoadResult, cwd: &Path, env: &Env) {
    let fresh = load_native(cwd, env);
    assert_eq!(cached.view, fresh.view);
    assert_eq!(cached.diagnostics, fresh.diagnostics);
    assert_eq!(cached.layers, fresh.layers);
    assert_eq!(cached.sources, fresh.sources);
    assert_eq!(cached.profile, fresh.profile);
    assert_eq!(cached.home, fresh.home);
}

/// [`load_native_cached`] judged a minute from now, so the files a test just wrote (fresh status
/// change times) count as settled.
fn cached(cwd: &Path, env: &Env) -> Arc<LoadResult> {
    load_native_cached_at(cwd, env, SystemTime::now() + Duration::from_secs(60))
}

#[test]
fn load_native_cached_reuses_an_unchanged_load() {
    let t = Tree::new();
    write_aged(
        &t,
        "home/.omo/omo.jsonc",
        r#"{"models": {"fast": {"model": "p/m"}}, "categories": {"q": {"model": "fast"}}}"#,
        60,
    );
    write_aged(
        &t,
        "home/p/.omo/omo.jsonc",
        r#"{"disabled_skills": ["x"]}"#,
        60,
    );
    let cwd = t.root.join("home/p");
    let env = t.env();
    let first = cached(&cwd, &env);
    let second = cached(&cwd, &env);
    assert!(Arc::ptr_eq(&first, &second));
    assert_fresh(&second, &cwd, &env);
    assert_eq!(second.view["categories"]["q"]["model"], json!("p/m"));
    assert_eq!(second.view["disabled_skills"], json!(["x"]));
}

#[test]
fn load_native_cached_reloads_an_edited_layer() {
    let t = Tree::new();
    let cwd = t.mkdir("home/p");
    let env = t.env();
    write_aged(
        &t,
        "home/p/.omo/omo.jsonc",
        r#"{"disabled_skills": ["x"]}"#,
        60,
    );
    let first = cached(&cwd, &env);
    write_aged(
        &t,
        "home/p/.omo/omo.jsonc",
        r#"{"disabled_skills": ["y"]}"#,
        30,
    );
    let edited = cached(&cwd, &env);
    assert!(!Arc::ptr_eq(&first, &edited));
    assert_fresh(&edited, &cwd, &env);
    assert_eq!(edited.view["disabled_skills"], json!(["y"]));
    assert!(Arc::ptr_eq(&edited, &cached(&cwd, &env)));
}

/// A layer swapped (`rsync -a`, a restore: a new file renamed over the old one) for one of the same
/// length carrying the old modification time still reloads: the inode differs.
#[cfg(unix)]
#[test]
fn load_native_cached_reloads_a_same_length_layer_swapped_in_with_its_old_time() {
    let t = Tree::new();
    let cwd = t.mkdir("home/p");
    let env = t.env();
    let path = write_aged(
        &t,
        "home/p/.omo/omo.jsonc",
        r#"{"disabled_skills": ["x"]}"#,
        60,
    );
    let modified = std::fs::metadata(&path)
        .expect("stat")
        .modified()
        .expect("mtime");
    let first = cached(&cwd, &env);
    assert!(Arc::ptr_eq(&first, &cached(&cwd, &env)));
    assert_eq!(first.view["disabled_skills"], json!(["x"]));
    let swap = t.write("home/p/.omo/omo.jsonc.new", r#"{"disabled_skills": ["y"]}"#);
    std::fs::File::options()
        .write(true)
        .open(&swap)
        .expect("open")
        .set_modified(modified)
        .expect("restore the modification time");
    std::fs::rename(&swap, &path).expect("swap the layer in");
    let replaced = std::fs::metadata(&path).expect("stat");
    assert_eq!(replaced.modified().expect("mtime"), modified);
    assert_eq!(replaced.len(), r#"{"disabled_skills": ["x"]}"#.len() as u64);
    let reloaded = cached(&cwd, &env);
    assert!(!Arc::ptr_eq(&first, &reloaded));
    assert_fresh(&reloaded, &cwd, &env);
    assert_eq!(reloaded.view["disabled_skills"], json!(["y"]));
}

/// A layer whose status changed within the racy window is not cached even when its modification
/// time is old (an in-place rewrite with the time put back can keep every other stamp field).
#[cfg(unix)]
#[test]
fn load_native_cached_skips_a_layer_whose_status_changed_recently() {
    use std::os::unix::fs::MetadataExt;
    let t = Tree::new();
    let cwd = t.mkdir("home/p");
    let env = t.env();
    let path = write_aged(
        &t,
        "home/p/.omo/omo.jsonc",
        r#"{"disabled_skills": ["x"]}"#,
        60,
    );
    let meta = std::fs::metadata(&path).expect("stat");
    let changed = SystemTime::UNIX_EPOCH
        + Duration::new(
            u64::try_from(meta.ctime()).expect("ctime after the epoch"),
            u32::try_from(meta.ctime_nsec()).expect("ctime nanoseconds"),
        );
    let racy = changed + Duration::from_secs(1);
    let first = load_native_cached_at(&cwd, &env, racy);
    assert!(!Arc::ptr_eq(
        &first,
        &load_native_cached_at(&cwd, &env, racy)
    ));
    let settled = changed + Duration::from_secs(3);
    let kept = load_native_cached_at(&cwd, &env, settled);
    assert!(Arc::ptr_eq(
        &kept,
        &load_native_cached_at(&cwd, &env, settled)
    ));
    assert_fresh(&kept, &cwd, &env);
}

#[test]
fn load_native_cached_reloads_a_created_layer() {
    let t = Tree::new();
    let cwd = t.mkdir("home/p");
    let env = t.env();
    let first = cached(&cwd, &env);
    assert_eq!(first.sources.len(), 1);
    write_aged(
        &t,
        "home/.omo/omo.jsonc",
        r#"{"disabled_skills": ["u"]}"#,
        60,
    );
    let with_user = cached(&cwd, &env);
    assert!(!Arc::ptr_eq(&first, &with_user));
    assert_fresh(&with_user, &cwd, &env);
    assert_eq!(with_user.view["disabled_skills"], json!(["u"]));
    write_aged(
        &t,
        "home/p/.omo/omo.jsonc",
        r#"{"disabled_skills": ["p"]}"#,
        60,
    );
    let with_project = cached(&cwd, &env);
    assert!(!Arc::ptr_eq(&with_user, &with_project));
    assert_fresh(&with_project, &cwd, &env);
    assert_eq!(with_project.sources.len(), 2);
    assert_eq!(with_project.view["disabled_skills"], json!(["p"]));
}

#[test]
fn load_native_cached_reloads_after_a_layer_is_deleted() {
    let t = Tree::new();
    let cwd = t.mkdir("home/p");
    let env = t.env();
    let project = write_aged(
        &t,
        "home/p/.omo/omo.jsonc",
        r#"{"disabled_skills": ["x"]}"#,
        60,
    );
    let first = cached(&cwd, &env);
    assert_eq!(first.sources.len(), 2);
    std::fs::remove_file(&project).expect("remove");
    let deleted = cached(&cwd, &env);
    assert!(!Arc::ptr_eq(&first, &deleted));
    assert_fresh(&deleted, &cwd, &env);
    assert_eq!(deleted.sources.len(), 1);
    assert_ne!(deleted.view.get("disabled_skills"), Some(&json!(["x"])));
}

#[test]
fn load_native_cached_keeps_each_cwd_apart() {
    let t = Tree::new();
    let env = t.env();
    write_aged(
        &t,
        "home/a/.omo/omo.jsonc",
        r#"{"disabled_skills": ["a"]}"#,
        60,
    );
    write_aged(
        &t,
        "home/b/.omo/omo.jsonc",
        r#"{"disabled_skills": ["b"]}"#,
        60,
    );
    let a_cwd = t.root.join("home/a");
    let b_cwd = t.root.join("home/b");
    let a = cached(&a_cwd, &env);
    let b = cached(&b_cwd, &env);
    assert_eq!(a.view["disabled_skills"], json!(["a"]));
    assert_eq!(b.view["disabled_skills"], json!(["b"]));
    assert!(Arc::ptr_eq(&a, &cached(&a_cwd, &env)));
    assert!(Arc::ptr_eq(&b, &cached(&b_cwd, &env)));
    assert_fresh(&a, &a_cwd, &env);
    assert_fresh(&b, &b_cwd, &env);
}

#[test]
fn load_native_cached_reloads_for_another_environment() {
    let t = Tree::new();
    write_aged(
        &t,
        "home/.omo/omo.jsonc",
        r#"{"profiles": {"work": {"disabled_skills": ["w"]}}}"#,
        60,
    );
    let cwd = t.mkdir("home/p");
    let env = t.env();
    let mut work = t.env();
    work.insert("OMO_PROFILE".into(), "work".into());
    let base = cached(&cwd, &env);
    let profiled = cached(&cwd, &work);
    assert!(!Arc::ptr_eq(&base, &profiled));
    assert_eq!(profiled.profile.as_deref(), Some("work"));
    assert_fresh(&base, &cwd, &env);
    assert_fresh(&profiled, &cwd, &work);
}
