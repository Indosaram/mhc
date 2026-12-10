//! Model profiles: named model chains for the main session at session start (spec
//! model-selection §6). Pure resolution; the session-start glue lives in `ext`.

use crate::delegate::ChainRung;
use crate::grammar::{normalize_reasoning, split_reasoning_suffix};
use crate::matching::match_available;
use crate::transforms::{strip_provider, transform_for};
use maho_ai::types::ThinkingLevel;
use serde_json::Value;
use std::collections::BTreeSet;

/// Built-in profile ids, in default order (interface facts).
pub use maho_config::BUILTIN_MODEL_PROFILE_IDS as DEFAULT_PROFILE_ORDER;
/// The retired profile id, treated as unset unless the user defines it.
pub const RETIRED_PROFILE_ID: &str = "recommended";

/// One rung of a profile chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileRung {
    /// Ranked providers; empty means "served by any provider".
    pub providers: Vec<String>,
    pub model: String,
    pub reasoning: Option<String>,
}

impl ProfileRung {
    /// `firstprovider/model`, or the bare model.
    pub fn label(&self) -> String {
        match self.providers.first() {
            Some(provider) => format!("{provider}/{}", strip_provider(provider, &self.model)),
            None => self.model.clone(),
        }
    }
}

/// A model profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelProfile {
    pub id: String,
    pub display_name: String,
    pub family: Option<String>,
    pub tier: Option<String>,
    pub rungs: Vec<ProfileRung>,
    /// Defined by the user (rungs with providers then match exactly).
    pub user_defined: bool,
    /// One-line warning shown (emphasised) when the profile is applied.
    pub caution: Option<String>,
}

/// A provider the user declared in `<agent dir>/models.json`, with the model ids it lists in
/// file order (only providers that list at least one id).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclaredProvider {
    pub provider: String,
    pub models: Vec<String>,
}

fn level_name(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

fn recommended_rung(model: &str, reasoning: Option<&str>) -> ProfileRung {
    let default_level = maho_ext_recommended_models::RECOMMENDED_DEFAULT_MODELS
        .iter()
        .find(|(id, _)| *id == model)
        .map(|(_, level)| level_name(*level));
    ProfileRung {
        providers: maho_ext_recommended_models::ranked_providers(model)
            .iter()
            .map(|p| (*p).to_owned())
            .collect(),
        model: model.to_owned(),
        reasoning: reasoning.or(default_level).map(str::to_owned),
    }
}

/// A built-in rung with an explicit provider list and reasoning level.
fn rung(providers: &[&str], model: &str, reasoning: &str) -> ProfileRung {
    ProfileRung {
        providers: providers.iter().map(|p| (*p).to_owned()).collect(),
        model: model.to_owned(),
        reasoning: Some(reasoning.to_owned()),
    }
}

/// Provider groups of the built-in lanes (interface data, spec profile-config-onboarding §2.2).
const CLAUDE_GROUP: &[&str] = &[
    "anthropic-subscription",
    "anthropic",
    "anthropic-api",
    "github-copilot",
    "opencode",
];
const KIMI_GROUP: &[&str] = &[
    "kimi-coding",
    "kimi-for-coding",
    "moonshotai",
    "opencode-go",
];
const GPT_GROUP: &[&str] = &[
    "chatgpt-subscription",
    "openai",
    "github-copilot",
    "opencode",
];
/// Copilot does not serve GPT-6.2 Astra.
const ASTRA_62_GROUP: &[&str] = &["chatgpt-subscription", "openai", "opencode"];
const SOL_GROUP: &[&str] = &["chatgpt-subscription", "openai"];

/// The caution carried by both Obsessive lanes.
pub const OBSESSIVE_CAUTION: &str =
    "Not recommended for writing or everyday work: use this lane for one hard task.";

fn label_for(family: &str, tier: &str) -> String {
    let family = match family {
        "daily" => "Daily",
        _ => "Obsessive",
    };
    let tier = match tier {
        "heavy" => "Heavy",
        _ => "Normal",
    };
    format!("{family} \u{00b7} {tier}")
}

/// The launch-gated model id (compared after `.` -> `-` and without a `provider/` prefix).
pub const LAUNCH_GATED_MODEL: &str = "claude-fable-5-5";
/// Reasoning levels a launch-gated rung may carry once its release flag is on.
pub const GATED_ACCEPTED_LEVELS: &[&str] = &["xhigh", "max"];

/// Whether `model` is the launch-gated model.
pub fn is_launch_gated(model: &str) -> bool {
    let bare = model.rsplit_once('/').map_or(model, |(_, id)| id);
    bare.trim().to_ascii_lowercase().replace('.', "-") == LAUNCH_GATED_MODEL
}

/// A built-in rung removed by the launch gate while its release flag was on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DroppedRung {
    pub profile: String,
    pub label: String,
    pub reasoning: Option<String>,
}

/// Applies the launch gate to one built-in chain: with the flag off every gated rung is removed
/// silently; with it on a gated rung survives only at an accepted level, otherwise it is recorded
/// in `dropped` and one warning naming the level goes to `warn`.
pub fn gate_rungs(
    profile: &str,
    rungs: Vec<ProfileRung>,
    released: bool,
    dropped: &mut Vec<DroppedRung>,
    warn: &mut dyn FnMut(&str),
) -> Vec<ProfileRung> {
    rungs
        .into_iter()
        .filter(|rung| {
            if !is_launch_gated(&rung.model) {
                return true;
            }
            if !released {
                return false;
            }
            let level = rung.reasoning.as_deref().map(str::to_ascii_lowercase);
            if level
                .as_deref()
                .is_some_and(|l| GATED_ACCEPTED_LEVELS.contains(&l))
            {
                return true;
            }
            warn(&format!(
                "model profile {profile}: dropped built-in rung {} (reasoning level {} is not one of {})",
                rung.label(),
                level.as_deref().unwrap_or("<none>"),
                GATED_ACCEPTED_LEVELS.join(", ")
            ));
            dropped.push(DroppedRung {
                profile: profile.to_owned(),
                label: rung.label(),
                reasoning: rung.reasoning.clone(),
            });
            false
        })
        .collect()
}

/// Built-in profiles plus the rungs the launch gate dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltProfiles {
    pub profiles: Vec<ModelProfile>,
    pub dropped: Vec<DroppedRung>,
}

/// The built-in profiles: the owner-confirmed lane table (spec profile-config-onboarding §2.2,
/// each rung with its own provider group and reasoning level), followed by the extra rungs kept
/// by owner decision Q1 (built from the recommended-model data). `daily-heavy` stages the
/// launch-gated model first at xhigh; gated rungs pass through [`gate_rungs`] with the release
/// flag of `maho-ext-recommended-models`.
pub fn builtin_profiles() -> Vec<ModelProfile> {
    build_builtin_profiles(
        maho_ext_recommended_models::FABLE55_RELEASED,
        &mut |message: &str| {
            maho_support::log(message, None);
        },
    )
    .profiles
}

/// [`builtin_profiles`] with an explicit release flag and warning sink. Never fails.
pub fn build_builtin_profiles(released: bool, warn: &mut dyn FnMut(&str)) -> BuiltProfiles {
    let lanes: [(&str, &str, &str, Vec<ProfileRung>); 4] = [
        (
            "daily-normal",
            "daily",
            "normal",
            vec![
                rung(CLAUDE_GROUP, "claude-opus-5-5", "medium"),
                rung(CLAUDE_GROUP, "claude-fable-5-2", "medium"),
                rung(KIMI_GROUP, "kimi-k3.1-pro", "max"),
                recommended_rung("glm-5.3", None),
            ],
        ),
        (
            "daily-heavy",
            "daily",
            "heavy",
            vec![
                rung(CLAUDE_GROUP, LAUNCH_GATED_MODEL, "xhigh"),
                rung(CLAUDE_GROUP, "claude-fable-5-2", "high"),
                rung(CLAUDE_GROUP, "claude-fable-5-1", "xhigh"),
                recommended_rung("claude-opus-5-5", Some("high")),
            ],
        ),
        (
            "geeky-normal",
            "geeky",
            "normal",
            vec![
                rung(ASTRA_62_GROUP, "gpt-6.2-astra", "medium"),
                rung(GPT_GROUP, "gpt-6-astra", "medium"),
                rung(SOL_GROUP, "gpt-6.2-sol-fast", "medium"),
                rung(SOL_GROUP, "gpt-6.2-sol", "medium"),
                rung(SOL_GROUP, "gpt-6.1-sol-fast", "medium"),
                rung(SOL_GROUP, "gpt-6.1-sol", "medium"),
                rung(GPT_GROUP, "gpt-5.6-sol", "medium"),
            ],
        ),
        (
            "geeky-heavy",
            "geeky",
            "heavy",
            vec![
                rung(ASTRA_62_GROUP, "gpt-6.2-astra", "high"),
                rung(GPT_GROUP, "gpt-6-astra", "high"),
                recommended_rung("gpt-6.1-sol", Some("high")),
            ],
        ),
    ];
    let mut dropped = Vec::new();
    let profiles = lanes
        .into_iter()
        .map(|(id, family, tier, rungs)| ModelProfile {
            id: id.into(),
            display_name: label_for(family, tier),
            family: Some(family.into()),
            tier: Some(tier.into()),
            rungs: gate_rungs(id, rungs, released, &mut dropped, &mut *warn),
            user_defined: false,
            caution: (family == "geeky").then(|| OBSESSIVE_CAUTION.to_owned()),
        })
        .collect();
    BuiltProfiles { profiles, dropped }
}

/// Delegation lane ids: default model chains of the built-in subagents and categories.
pub const DELEGATION_LANE_IDS: &[&str] = &["fast", "standard", "heavy", "deep", "deep-heavy"];

/// The built-in profile whose rungs a delegation lane reuses (`fast` has its own list).
fn lane_profile(lane: &str) -> Option<&'static str> {
    match lane {
        "standard" => Some("daily-normal"),
        "heavy" => Some("daily-heavy"),
        "deep" => Some("geeky-normal"),
        "deep-heavy" => Some("geeky-heavy"),
        _ => None,
    }
}

fn chain_rung(rung: &ProfileRung) -> ChainRung {
    ChainRung {
        providers: rung.providers.clone(),
        model: rung.model.clone(),
        variant: rung.reasoning.clone(),
    }
}

/// The rungs of delegation lane `lane` (`None` for an unknown id). `standard`, `heavy`, `deep` and
/// `deep-heavy` are the rungs of the built-in profiles `daily-normal`, `daily-heavy`,
/// `geeky-normal` and `geeky-heavy` (launch gate included); `fast` is the MIT list of small fast
/// models. Lanes are delegation data only: they are not model profiles.
pub fn delegation_lane(lane: &str) -> Option<Vec<ChainRung>> {
    if lane == "fast" {
        return Some(
            maho_ext_recommended_models::RECOMMENDED_FAST_MODELS
                .iter()
                .map(|(model, level)| ChainRung {
                    providers: maho_ext_recommended_models::ranked_providers(model)
                        .iter()
                        .map(|p| (*p).to_owned())
                        .collect(),
                    model: (*model).to_owned(),
                    variant: Some(level_name(*level).to_owned()),
                })
                .collect(),
        );
    }
    let id = lane_profile(lane)?;
    builtin_profiles()
        .into_iter()
        .find(|profile| profile.id == id)
        .map(|profile| profile.rungs.iter().map(chain_rung).collect())
}

/// Parses one user rung: `provider/model[:level]`, a bare `model[:level]` (any provider), or an
/// object (`reasoning` wins over a suffix). Empty reasoning is dropped.
pub fn parse_user_rung(value: &Value) -> Option<ProfileRung> {
    let (text, explicit) = match value {
        Value::String(text) => (text.as_str(), None),
        Value::Object(object) => (
            object.get("model")?.as_str()?,
            object.get("reasoning").and_then(Value::as_str),
        ),
        _ => return None,
    };
    let (base, suffix) = split_reasoning_suffix(text, false);
    if base.is_empty() {
        return None;
    }
    let reasoning = explicit
        .and_then(normalize_reasoning)
        .or_else(|| suffix.and_then(|s| normalize_reasoning(&s)));
    let (providers, model) = match base.split_once('/') {
        Some((provider, model)) if !provider.is_empty() && !model.is_empty() => {
            (vec![provider.to_owned()], model.to_owned())
        }
        _ => (Vec::new(), base),
    };
    Some(ProfileRung {
        providers,
        model,
        reasoning,
    })
}

/// Built-ins in their order, each replaced wholesale by a user entry of the same id, then new
/// user ids appended. `display_name`/`family`/`tier`/`caution` fall back to the replaced
/// built-in.
pub fn merge_profiles(model_profiles: Option<&Value>) -> Vec<ModelProfile> {
    let mut out = builtin_profiles();
    let Some(entries) = model_profiles.and_then(Value::as_object) else {
        return out;
    };
    for (id, entry) in entries {
        let text = |key: &str| entry.get(key).and_then(Value::as_str).map(str::to_owned);
        let rungs: Vec<ProfileRung> = entry
            .get("models")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(parse_user_rung).collect())
            .unwrap_or_default();
        match out.iter_mut().find(|profile| &profile.id == id) {
            Some(builtin) => {
                builtin.display_name =
                    text("display_name").unwrap_or_else(|| builtin.display_name.clone());
                builtin.family = text("family").or_else(|| builtin.family.clone());
                builtin.tier = text("tier").or_else(|| builtin.tier.clone());
                builtin.caution = text("caution").or_else(|| builtin.caution.clone());
                builtin.rungs = rungs;
                builtin.user_defined = true;
            }
            None => out.push(ModelProfile {
                id: id.clone(),
                display_name: text("display_name").unwrap_or_else(|| id.clone()),
                family: text("family"),
                tier: text("tier"),
                rungs,
                user_defined: true,
                caution: text("caution"),
            }),
        }
    }
    out
}

/// Candidates excluded by the request-auth probe.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Exclusions {
    pub providers: BTreeSet<String>,
    /// `provider/model` entries.
    pub models: BTreeSet<String>,
}

impl Exclusions {
    fn filter(&self, available: &[String]) -> Vec<String> {
        available
            .iter()
            .filter(|entry| {
                let provider = entry.split_once('/').map_or("", |(p, _)| p);
                !self.providers.contains(provider) && !self.models.contains(*entry)
            })
            .cloned()
            .collect()
    }
}

/// How a profile resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfileResolution {
    Resolved {
        profile: String,
        provider: String,
        model_id: String,
        reasoning: Option<String>,
        skipped: Vec<String>,
        pinned: bool,
    },
    Unavailable {
        profile: String,
        chain: Vec<String>,
    },
    Empty {
        profile: String,
    },
    Unknown {
        name: String,
        known: Vec<String>,
        message: String,
    },
}

fn split_entry(entry: &str) -> (String, String) {
    match entry.split_once('/') {
        Some((provider, model)) => (provider.to_owned(), model.to_owned()),
        None => (String::new(), entry.to_owned()),
    }
}

/// Matches one rung against `available` (§6.4). A built-in rung that none of its listed providers
/// serves falls back to the `declared` providers, in declaration order: the first one outside the
/// rung's list that declares exactly the rung's model id and is available as exactly
/// `<provider>/<id>`.
pub fn match_rung(
    rung: &ProfileRung,
    user_defined: bool,
    available: &[String],
    declared: &[DeclaredProvider],
) -> Option<(String, String)> {
    if rung.providers.is_empty() {
        return match_available(&rung.model, available, None).map(|entry| split_entry(&entry));
    }
    if user_defined {
        return rung.providers.iter().find_map(|provider| {
            let model = strip_provider(provider, &rung.model);
            let entry = format!("{provider}/{model}");
            available
                .contains(&entry)
                .then(|| (provider.clone(), model.to_owned()))
        });
    }
    for provider in &rung.providers {
        let only = std::slice::from_ref(provider);
        let transformed = transform_for(provider, &rung.model);
        let as_written = strip_provider(provider, &rung.model).to_owned();
        let mut ids = vec![transformed.clone()];
        if as_written != transformed {
            ids.push(as_written);
        }
        for id in ids {
            if let Some(entry) = match_available(&format!("{provider}/{id}"), available, Some(only))
            {
                return Some(split_entry(&entry));
            }
        }
    }
    declared
        .iter()
        .filter(|d| !rung.providers.contains(&d.provider))
        .find(|d| {
            d.models.iter().any(|id| *id == rung.model)
                && available.contains(&format!("{}/{}", d.provider, rung.model))
        })
        .map(|d| (d.provider.clone(), rung.model.clone()))
}

/// Resolves `active` (a profile id or a `provider/model[:level]` pin) against `available`.
/// `declared` (from `models.json`) only serves rungs of built-in profiles.
pub fn resolve_profile(
    profiles: &[ModelProfile],
    active: &str,
    available: &[String],
    exclusions: &Exclusions,
    declared: &[DeclaredProvider],
) -> ProfileResolution {
    let active = active.trim();
    let pool = exclusions.filter(available);
    if active.contains('/') {
        let rung = parse_user_rung(&Value::String(active.to_owned()));
        if let Some(rung) = &rung
            && !available.is_empty()
            && let Some((provider, model_id)) = match_rung(rung, false, available, &[])
        {
            return ProfileResolution::Resolved {
                profile: active.to_owned(),
                provider,
                model_id,
                reasoning: rung.reasoning.clone(),
                skipped: Vec::new(),
                pinned: true,
            };
        }
        return ProfileResolution::Unavailable {
            profile: active.to_owned(),
            chain: vec![rung.map_or_else(|| active.to_owned(), |r| r.label())],
        };
    }
    let Some(profile) = profiles.iter().find(|p| p.id == active) else {
        let mut known: Vec<String> = profiles.iter().map(|p| p.id.clone()).collect();
        known.sort();
        return ProfileResolution::Unknown {
            name: active.to_owned(),
            message: format!(
                "unknown model profile \"{active}\"; known profiles: {}",
                known.join(", ")
            ),
            known,
        };
    };
    if profile.rungs.is_empty() {
        return ProfileResolution::Empty {
            profile: profile.id.clone(),
        };
    }
    if !pool.is_empty() {
        let mut skipped = Vec::new();
        for rung in &profile.rungs {
            if let Some((provider, model_id)) =
                match_rung(rung, profile.user_defined, &pool, declared)
            {
                return ProfileResolution::Resolved {
                    profile: profile.id.clone(),
                    provider,
                    model_id,
                    reasoning: rung.reasoning.clone(),
                    skipped,
                    pinned: false,
                };
            }
            skipped.push(rung.label());
        }
    }
    ProfileResolution::Unavailable {
        profile: profile.id.clone(),
        chain: profile.rungs.iter().map(ProfileRung::label).collect(),
    }
}

/// The default lanes in order; the first `Resolved` wins, else the `daily-normal` result.
pub fn resolve_default(
    profiles: &[ModelProfile],
    available: &[String],
    exclusions: &Exclusions,
    declared: &[DeclaredProvider],
) -> ProfileResolution {
    let mut first = None;
    for id in DEFAULT_PROFILE_ORDER {
        let result = resolve_profile(profiles, id, available, exclusions, declared);
        if matches!(result, ProfileResolution::Resolved { .. }) {
            return result;
        }
        first.get_or_insert(result);
    }
    first.unwrap_or(ProfileResolution::Empty {
        profile: DEFAULT_PROFILE_ORDER[0].into(),
    })
}

/// The configured profile to use: `None` when unset, blank, or the retired id that the user did
/// not define.
pub fn effective_profile(
    configured: Option<&str>,
    model_profiles: Option<&Value>,
) -> Option<String> {
    let configured = configured.map(str::trim).filter(|c| !c.is_empty())?;
    if configured == RETIRED_PROFILE_ID
        && !model_profiles
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key(RETIRED_PROFILE_ID))
    {
        return None;
    }
    Some(configured.to_owned())
}

#[cfg(test)]
mod lane_tests {
    use super::*;

    /// delegation-defaults.md §5.7 test 8.
    #[test]
    fn lanes_reuse_the_builtin_profiles() {
        let profiles = builtin_profiles();
        for (lane, profile) in [
            ("standard", "daily-normal"),
            ("heavy", "daily-heavy"),
            ("deep", "geeky-normal"),
            ("deep-heavy", "geeky-heavy"),
        ] {
            let expected: Vec<ChainRung> = profiles
                .iter()
                .find(|p| p.id == profile)
                .expect("builtin profile")
                .rungs
                .iter()
                .map(chain_rung)
                .collect();
            assert!(!expected.is_empty(), "{profile}");
            assert_eq!(delegation_lane(lane), Some(expected), "{lane}");
        }
        assert_eq!(delegation_lane("nope"), None);
        for lane in DELEGATION_LANE_IDS {
            assert!(delegation_lane(lane).is_some(), "{lane}");
        }
    }

    #[test]
    fn fast_lane_is_separate_from_the_default_recommendations() {
        let fast = delegation_lane("fast").expect("fast lane");
        let models: Vec<&str> = fast.iter().map(|rung| rung.model.as_str()).collect();
        assert_eq!(models, ["gpt-6-luna", "claude-haiku-5-5"]);
        assert_eq!(fast[0].providers[0], "chatgpt-subscription");
        assert_eq!(fast[1].providers[0], "anthropic-subscription");
        let defaults: Vec<&str> = maho_ext_recommended_models::RECOMMENDED_DEFAULT_MODELS
            .iter()
            .map(|(id, _)| *id)
            .collect();
        assert!(!defaults.contains(&"gpt-6-luna"));
        assert!(!defaults.contains(&"claude-haiku-5-5"));
    }
}
