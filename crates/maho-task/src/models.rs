//! Model choice for a delegated task: an explicit model, a category (built-in or configured) or
//! the agent's own models or lane, resolved with `maho_model_select::resolve_delegate_model`
//! (spec model-selection §5.4; built-in categories and lanes: delegation-defaults.md §4-§5).
use crate::agents::AgentDefinition;
use maho_model_select::transforms::transform_for;
use maho_model_select::{
    ChainRung, DelegateChoice, DelegateInput, delegation_lane, normalize_reasoning,
    resolve_delegate_model,
};
use serde_json::Value;

/// Thinking levels the child CLI accepts (`--thinking`).
pub const THINKING_LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// What the caller asked for.
#[derive(Clone, Debug, Default)]
pub struct ModelRequest<'a> {
    pub explicit_model: Option<&'a str>,
    pub category: Option<&'a str>,
}

/// Inputs that do not come from the call.
#[derive(Clone, Debug, Default)]
pub struct ModelContext<'a> {
    /// The harness configuration view (`maho_config::load_native(..).view`).
    pub view: Option<&'a Value>,
    /// `provider/id` of every model with usable credentials (empty = unknown).
    pub available: &'a [String],
    /// `provider/id` of the delegating session's model.
    pub parent_model: Option<&'a str>,
}

/// The model a child runs on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelChoice {
    /// `provider/id` (or a bare id); `None` lets the child use its own default.
    pub model: Option<String>,
    pub thinking: Option<String>,
    /// Text appended to the child's system prompt (category `prompt_append`).
    pub prompt_append: Option<String>,
    /// Tools the category disables (`tools: { name: false }`).
    pub disabled_tools: Vec<String>,
    /// How the model was chosen (`explicit`, `category:<name>`, `agent`, `fallback`, `parent`).
    pub source: String,
    /// The candidates a first run may be re-routed to when its provider cannot authenticate
    /// (task.md Delta D4); `None` for an explicit or parent-only choice.
    pub fallback: Option<FallbackPlan>,
}

/// The inputs of a category's or agent's model choice, kept so a first run that fails with a
/// credential failure can be resolved again without the failing provider (task.md Delta D4).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FallbackPlan {
    /// The category's or agent's model references, in order.
    pub models: Vec<String>,
    /// The parent session's model (the last candidate).
    pub parent_model: Option<String>,
    /// `provider/id` of every model with usable credentials.
    pub available: Vec<String>,
    /// Reasoning level configured for the choice.
    pub reasoning: Option<String>,
}

/// The provider part of `provider/id` (`None` for a bare id).
fn provider_part(model: &str) -> Option<&str> {
    crate::credentials::split_model(model).map(|(provider, _)| provider)
}

/// Resolves `plan` again without the candidates on a `dropped` provider (same rules as
/// [`choose_model`]); `(model, thinking)` or `None` when no candidate remains.
pub fn resolve_without(
    plan: &FallbackPlan,
    dropped: &[String],
) -> Option<(String, Option<String>)> {
    let keep =
        |model: &String| provider_part(model).is_none_or(|p| !dropped.iter().any(|d| d == p));
    let mut models: Vec<String> = plan.models.iter().filter(|m| keep(m)).cloned().collect();
    let parent = plan.parent_model.clone().filter(|m| keep(m));
    if models.is_empty() && parent.is_none() {
        return None;
    }
    if let Some(parent) = &parent
        && !models.is_empty()
        && !models.contains(parent)
    {
        models.push(parent.clone());
    }
    let mut models = models.into_iter();
    let input = DelegateInput {
        user_model: models.next(),
        user_fallbacks: models.collect(),
        available: plan.available.clone(),
        system_default: parent.clone(),
        has_model_cache: !plan.available.is_empty(),
        ..DelegateInput::default()
    };
    match resolve_delegate_model(&input) {
        DelegateChoice::Resolved(resolved) if keep(&resolved.model) => {
            let thinking =
                thinking_of(resolved.variant.as_deref()).or(thinking_of(plan.reasoning.as_deref()));
            Some((resolved.model, thinking))
        }
        DelegateChoice::Resolved(_) => None,
        DelegateChoice::Deferred | DelegateChoice::None => {
            parent.map(|model| (model, thinking_of(plan.reasoning.as_deref())))
        }
    }
}

/// A category that exists without configuration. The user's `categories.<name>` entry layers on
/// top of it; the configuration view itself never contains these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinCategory {
    pub name: &'static str,
    pub description: &'static str,
    /// Delegation lane supplying the default model chain.
    pub lane: &'static str,
    pub reasoning: &'static str,
    pub prompt_append: Option<&'static str>,
}

const DEEP_LOW_APPEND: &str = "Carry the work through to the end on your own; do not come back with questions. In your report, state the choices you made and the evidence behind each.";

/// The built-in categories (names are interface facts).
pub const BUILTIN_CATEGORIES: &[BuiltinCategory] = &[
    BuiltinCategory {
        name: "quick",
        description: "Small chores whose change is already clear, done by a fast model in a few steps (a rename, a version bump, a git operation)",
        lane: "fast",
        reasoning: "low",
        prompt_append: Some(
            "Make exactly the change that was asked for and leave the code around it alone. Finish with the list of files you touched.",
        ),
    },
    BuiltinCategory {
        name: "unspecified-low",
        description: "General work that fits no other category, where a mid-tier model is enough",
        lane: "standard",
        reasoning: "medium",
        prompt_append: None,
    },
    BuiltinCategory {
        name: "unspecified-high",
        description: "General work that fits no other category but spans several files or needs a careful check (reviews, QA passes)",
        lane: "heavy",
        reasoning: "high",
        prompt_append: Some("Verify your result before you report it."),
    },
    BuiltinCategory {
        name: "deep-low",
        description: "Longer self-directed work: the subagent investigates, implements and checks a change on its own",
        lane: "deep",
        reasoning: "medium",
        prompt_append: Some(DEEP_LOW_APPEND),
    },
    BuiltinCategory {
        name: "deep-high",
        description: "Self-directed work like deep-low on an open-ended problem where a stronger model is worth the cost",
        lane: "deep-heavy",
        reasoning: "high",
        prompt_append: Some(
            "Carry the work through to the end on your own; do not come back with questions. In your report, state the choices you made and the evidence behind each, and name the options you considered and why you dropped them.",
        ),
    },
    BuiltinCategory {
        name: "ultrabrain",
        description: "Problems that need the strongest reasoning model: algorithms, subtle bugs, trade-off analysis, second opinions",
        lane: "deep-heavy",
        reasoning: "xhigh",
        prompt_append: Some(
            "Reason the problem through before you touch any file. A short, well-argued answer is worth more than broad edits.",
        ),
    },
    BuiltinCategory {
        name: "architect",
        description: "System and API design, module boundaries, migration plans",
        lane: "heavy",
        reasoning: "xhigh",
        prompt_append: Some(
            "Deliver the design together with its trade-offs. Change code only when the task asks for it.",
        ),
    },
    BuiltinCategory {
        name: "visual-engineering",
        description: "User-interface work whose result is judged by how it looks and moves",
        lane: "standard",
        reasoning: "medium",
        prompt_append: Some(
            "Look at the rendered result (a screenshot or the browser) before you report.",
        ),
    },
    BuiltinCategory {
        name: "artistry",
        description: "Problems where the obvious approach is not wanted and several different ideas should be tried",
        lane: "heavy",
        reasoning: "high",
        prompt_append: Some("Try at least two different directions before you settle on one."),
    },
    BuiltinCategory {
        name: "writing",
        description: "Text deliverables: READMEs, guides, release notes, commit and PR messages",
        lane: "standard",
        reasoning: "low",
        prompt_append: Some("Write in plain, concise language and leave out filler sections."),
    },
];

/// The built-in category `name`.
pub fn builtin_category(name: &str) -> Option<&'static BuiltinCategory> {
    BUILTIN_CATEGORIES
        .iter()
        .find(|category| category.name == name)
}

/// The user's `categories.<name>` entry (also when it disables the category).
fn user_category<'a>(view: Option<&'a Value>, name: &str) -> Option<&'a Value> {
    view?.get("categories")?.get(name)
}

fn disabled(fields: &Value) -> bool {
    fields.get("disable") == Some(&Value::Bool(true))
}

/// Names of the available categories: the built-ins in their order, then the configured ones;
/// an entry with `disable: true` removes either kind.
pub fn category_names(view: Option<&Value>) -> Vec<String> {
    let configured = view
        .and_then(|view| view.get("categories"))
        .and_then(Value::as_object);
    let is_disabled = |name: &str| {
        configured
            .and_then(|entries| entries.get(name))
            .is_some_and(disabled)
    };
    let mut names: Vec<String> = BUILTIN_CATEGORIES
        .iter()
        .filter(|category| !is_disabled(category.name))
        .map(|category| category.name.to_owned())
        .collect();
    for (name, fields) in configured.into_iter().flatten() {
        if !disabled(fields) && builtin_category(name).is_none() {
            names.push(name.clone());
        }
    }
    names
}

/// A category's description (the configured one, else the built-in one), for the tool
/// description.
pub fn category_description(view: Option<&Value>, name: &str) -> Option<String> {
    let user = user_category(view, name);
    if user.is_some_and(disabled) {
        return None;
    }
    user.and_then(|fields| fields.get("description"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| builtin_category(name).map(|category| category.description.to_owned()))
}

fn unknown_category(view: Option<&Value>, name: &str) -> String {
    let mut known = category_names(view);
    known.sort();
    if known.is_empty() {
        return format!(
            "Unknown category \"{name}\": every category is disabled in the configuration"
        );
    }
    format!(
        "Unknown category \"{name}\". Available categories: {}",
        known.join(", ")
    )
}

/// The rungs of delegation lane `lane` (empty for an unknown lane).
fn lane_chain(lane: &str) -> Vec<ChainRung> {
    delegation_lane(lane).unwrap_or_default()
}

/// `provider/model` candidates of a chain, rung by rung, for the credential re-routing plan.
fn chain_candidates(chain: &[ChainRung]) -> Vec<String> {
    let mut out = Vec::new();
    for rung in chain {
        for provider in &rung.providers {
            let candidate = format!("{provider}/{}", transform_for(provider, &rung.model));
            if !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

/// The model references of an enabled configured category, primary first (the same mapping
/// [`choose_model`] uses); empty when the category is unknown, disabled or names no model.
pub fn category_models(view: Option<&Value>, name: &str) -> Vec<String> {
    let Some(fields) = view
        .and_then(|view| view.get("categories"))
        .and_then(|categories| categories.get(name))
        .filter(|fields| fields.get("disable") != Some(&Value::Bool(true)))
    else {
        return Vec::new();
    };
    let (primary, fallbacks, _) = category_input(fields);
    primary.into_iter().chain(fallbacks).collect()
}

fn thinking_of(value: Option<&str>) -> Option<String> {
    let level = normalize_reasoning(value?)?;
    THINKING_LEVELS.contains(&level.as_str()).then_some(level)
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(text)) => vec![text.trim().to_owned()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .or_else(|| item.get("model").and_then(Value::as_str))
            })
            .map(|text| text.trim().to_owned())
            .collect(),
        _ => Vec::new(),
    }
    .into_iter()
    .filter(|text| !text.is_empty())
    .collect()
}

/// Mapping of one category definition (§5.4): `models` first entry + rest, else `model` +
/// `fallback_models`; reasoning from the selected entry, then `reasoning`, then legacy
/// `reasoningEffort`/`variant`.
fn category_input(fields: &Value) -> (Option<String>, Vec<String>, Option<String>) {
    let entries = fields.get("models").and_then(Value::as_array);
    if let Some(entries) = entries.filter(|entries| !entries.is_empty()) {
        let models = string_list(Some(&Value::Array(entries.clone())));
        let first_reasoning = entries[0]
            .get("reasoning")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut models = models.into_iter();
        return (models.next(), models.collect(), first_reasoning);
    }
    (
        fields
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned),
        string_list(fields.get("fallback_models")),
        None,
    )
}

/// Agent model references usable here: `@role` selectors (an oh-my-pi convention) are skipped.
fn usable(models: &[String]) -> Vec<String> {
    models
        .iter()
        .filter(|model| !model.starts_with('@'))
        .cloned()
        .collect()
}

/// Chooses the model, thinking level and category extras for one task.
///
/// # Errors
/// An unknown or disabled category (the message lists the available ones).
pub fn choose_model(
    agent: &AgentDefinition,
    request: &ModelRequest<'_>,
    context: &ModelContext<'_>,
) -> Result<ModelChoice, String> {
    let mut choice = ModelChoice::default();
    let mut input = DelegateInput {
        available: context.available.to_vec(),
        system_default: context.parent_model.map(str::to_owned),
        has_model_cache: !context.available.is_empty(),
        ..DelegateInput::default()
    };
    let mut reasoning = None;
    if let Some(model) = request.explicit_model.filter(|m| !m.trim().is_empty()) {
        input.user_model = Some(model.trim().to_owned());
        choice.source = "explicit".into();
    } else if let Some(category) = request.category.filter(|c| !c.trim().is_empty()) {
        let category = category.trim();
        let user = user_category(context.view, category);
        let builtin = builtin_category(category);
        if user.is_some_and(disabled) || (user.is_none() && builtin.is_none()) {
            return Err(unknown_category(context.view, category));
        }
        if let Some(fields) = user {
            let (user_model, fallbacks, entry_reasoning) = category_input(fields);
            input.user_model = user_model;
            input.user_fallbacks = fallbacks;
            reasoning = entry_reasoning
                .or_else(|| {
                    fields
                        .get("reasoning")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .or_else(|| {
                    ["reasoningEffort", "variant"]
                        .iter()
                        .find_map(|key| fields.get(key).and_then(Value::as_str))
                        .map(str::to_owned)
                });
            choice.prompt_append = fields
                .get("prompt_append")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(Value::Object(tools)) = fields.get("tools") {
                choice.disabled_tools = tools
                    .iter()
                    .filter(|(_, enabled)| **enabled == Value::Bool(false))
                    .map(|(name, _)| name.clone())
                    .collect();
            }
        }
        // The built-in supplies what the user entry leaves out (delegation-defaults.md §5.3).
        if let Some(builtin) = builtin {
            input.chain = lane_chain(builtin.lane);
            if reasoning.is_none() {
                reasoning = Some(builtin.reasoning.to_owned());
            }
            if choice.prompt_append.is_none() {
                choice.prompt_append = builtin.prompt_append.map(str::to_owned);
            }
        }
        choice.source = format!("category:{category}");
    } else {
        let mut models = usable(&agent.models).into_iter();
        input.user_model = models.next();
        input.user_fallbacks = models.collect();
        if input.user_model.is_none()
            && let Some(lane) = agent.lane.as_deref()
        {
            input.chain = lane_chain(lane);
        }
        choice.source = if input.user_model.is_some() || !input.chain.is_empty() {
            "agent".into()
        } else {
            "parent".into()
        };
    }
    if reasoning.is_none() {
        reasoning.clone_from(&agent.thinking_level);
    }
    // A lane's own reasoning gives way to the category's or agent's.
    if reasoning.is_some() {
        for rung in &mut input.chain {
            rung.variant = None;
        }
    }
    let rerouted =
        choice.source != "explicit" && (input.user_model.is_some() || !input.chain.is_empty());
    if rerouted {
        let models: Vec<String> = if input.user_model.is_some() {
            input
                .user_model
                .iter()
                .chain(&input.user_fallbacks)
                .cloned()
                .collect()
        } else {
            chain_candidates(&input.chain)
        };
        // The parent session's model is the last candidate of a category or agent choice.
        if let Some(parent) = context.parent_model.filter(|p| !p.trim().is_empty())
            && input.user_model.is_some()
            && input.user_model.as_deref() != Some(parent)
            && !input.user_fallbacks.iter().any(|m| m == parent)
        {
            input.user_fallbacks.push(parent.to_owned());
        }
        choice.fallback = Some(FallbackPlan {
            models,
            parent_model: context.parent_model.map(str::to_owned),
            available: context.available.to_vec(),
            reasoning: reasoning.clone(),
        });
    }
    let resolved = resolve_delegate_model(&input);
    match resolved {
        DelegateChoice::Resolved(resolved) => {
            // Without a user model, a result outside the chain and the user fallbacks is the
            // parent session's model (delegation-defaults.md §5.3 step 5).
            let parent =
                input.user_model.is_none() && resolved.rung.is_none() && !resolved.from_fallback;
            let fell_back = match resolved.rung {
                Some(index) => index > 0,
                None => resolved.from_fallback,
            };
            if parent {
                choice.source = "parent".into();
                choice.fallback = None;
            } else if fell_back {
                choice.source = format!("{} (fallback)", choice.source);
            }
            choice.model = Some(resolved.model);
            choice.thinking =
                thinking_of(resolved.variant.as_deref()).or(thinking_of(reasoning.as_deref()));
        }
        DelegateChoice::Deferred | DelegateChoice::None => {
            choice.model = context.parent_model.map(str::to_owned);
            choice.thinking = thinking_of(reasoning.as_deref());
            choice.source = "parent".into();
            choice.fallback = None;
        }
    }
    Ok(choice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::bundled_agents;
    use serde_json::json;

    fn task_agent() -> AgentDefinition {
        bundled_agents().remove(0)
    }

    #[test]
    fn parent_model_without_preferences() {
        let choice = choose_model(
            &task_agent(),
            &ModelRequest::default(),
            &ModelContext {
                parent_model: Some("p/main"),
                ..ModelContext::default()
            },
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("p/main"));
        assert_eq!(choice.source, "parent");
    }

    #[test]
    fn explicit_model_wins() {
        let choice = choose_model(
            &task_agent(),
            &ModelRequest {
                explicit_model: Some("x/y"),
                category: Some("ignored"),
            },
            &ModelContext::default(),
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("x/y"));
        assert_eq!(choice.source, "explicit");
    }

    #[test]
    fn category_models_fallback_and_extras() {
        let view = json!({"categories": {
            "fast": {"models": [{"model": "a/one", "reasoning": "low"}, "b/two"],
                     "prompt_append": "Be quick.", "tools": {"bash": false, "read": true}},
            "off": {"model": "c/three", "disable": true}
        }});
        let available = vec!["b/two".to_owned()];
        let choice = choose_model(
            &task_agent(),
            &ModelRequest {
                category: Some("fast"),
                ..ModelRequest::default()
            },
            &ModelContext {
                view: Some(&view),
                available: &available,
                parent_model: Some("p/main"),
            },
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("b/two"));
        assert_eq!(choice.thinking.as_deref(), Some("low"));
        assert_eq!(choice.prompt_append.as_deref(), Some("Be quick."));
        assert_eq!(choice.disabled_tools, ["bash"]);
        assert_eq!(choice.source, "category:fast (fallback)");
        let error = choose_model(
            &task_agent(),
            &ModelRequest {
                category: Some("off"),
                ..ModelRequest::default()
            },
            &ModelContext {
                view: Some(&view),
                ..ModelContext::default()
            },
        )
        .expect_err("disabled");
        assert!(error.contains("Available categories: "), "{error}");
        assert!(error.contains(", fast,"), "{error}");
        let names = category_names(Some(&view));
        assert_eq!(names.len(), BUILTIN_CATEGORIES.len() + 1);
        assert_eq!(names.last().map(String::as_str), Some("fast"));
    }

    fn agent(name: &str) -> AgentDefinition {
        bundled_agents()
            .into_iter()
            .find(|agent| agent.name == name)
            .expect("bundled agent")
    }

    const LUNA: &str = "chatgpt-subscription/gpt-6-luna";

    fn category(name: &str) -> ModelRequest<'_> {
        ModelRequest {
            category: Some(name),
            ..ModelRequest::default()
        }
    }

    /// delegation-defaults.md §5.7 tests 1-2.
    #[test]
    fn builtin_category_without_configuration() {
        let view = json!({});
        let available = vec![LUNA.to_owned()];
        let choice = choose_model(
            &task_agent(),
            &category("quick"),
            &ModelContext {
                view: Some(&view),
                available: &available,
                parent_model: Some("p/main"),
            },
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some(LUNA));
        assert_eq!(choice.thinking.as_deref(), Some("low"));
        assert_eq!(choice.source, "category:quick");
        assert_eq!(
            choice.prompt_append.as_deref(),
            builtin_category("quick").and_then(|c| c.prompt_append)
        );
        let plan = choice.fallback.expect("plan");
        assert_eq!(plan.models.first().map(String::as_str), Some(LUNA));
        let cold = choose_model(
            &task_agent(),
            &category("quick"),
            &ModelContext {
                view: Some(&view),
                available: &[],
                parent_model: Some("p/main"),
            },
        )
        .expect("no error on a cold cache");
        assert_eq!(cold.model.as_deref(), Some("p/main"));
        assert_eq!(cold.source, "parent");
        let other = vec!["z/unrelated".to_owned()];
        let none_in_lane = choose_model(
            &task_agent(),
            &category("ultrabrain"),
            &ModelContext {
                view: Some(&view),
                available: &other,
                parent_model: Some("p/main"),
            },
        )
        .expect("falls back to the parent");
        assert_eq!(none_in_lane.model.as_deref(), Some("p/main"));
        assert_eq!(none_in_lane.source, "parent");
        assert_eq!(none_in_lane.thinking.as_deref(), Some("xhigh"));
    }

    /// delegation-defaults.md §5.7 test 3.
    #[test]
    fn user_entry_layers_on_the_builtin() {
        let view = json!({"categories": {"quick": {"models": ["u/m"]}}});
        let context = ModelContext {
            view: Some(&view),
            available: &[],
            parent_model: Some("p/main"),
        };
        let choice = choose_model(&task_agent(), &category("quick"), &context).expect("choice");
        assert_eq!(choice.model.as_deref(), Some("u/m"));
        assert_eq!(choice.source, "category:quick");
        assert_eq!(choice.thinking.as_deref(), Some("low"));
        assert_eq!(
            choice.prompt_append.as_deref(),
            builtin_category("quick").and_then(|c| c.prompt_append)
        );
        let view = json!({"categories": {"quick": {"models": ["u/m"], "prompt_append": "P", "reasoning": "high"}}});
        let choice = choose_model(
            &task_agent(),
            &category("quick"),
            &ModelContext {
                view: Some(&view),
                ..context
            },
        )
        .expect("choice");
        assert_eq!(choice.prompt_append.as_deref(), Some("P"));
        assert_eq!(choice.thinking.as_deref(), Some("high"));
    }

    /// delegation-defaults.md §5.7 tests 4-6.
    #[test]
    fn category_listing_and_unknown_names() {
        let builtins: Vec<&str> = BUILTIN_CATEGORIES.iter().map(|c| c.name).collect();
        assert_eq!(
            builtins,
            [
                "quick",
                "unspecified-low",
                "unspecified-high",
                "deep-low",
                "deep-high",
                "ultrabrain",
                "architect",
                "visual-engineering",
                "artistry",
                "writing"
            ]
        );
        assert_eq!(category_names(Some(&json!({}))), builtins);
        assert_eq!(category_names(None), builtins);
        let mine = json!({"categories": {"mine": {"model": "a/b"}}});
        assert_eq!(category_names(Some(&mine)).len(), 11);
        assert!(category_description(Some(&json!({})), "writing").is_some());

        let view = json!({"categories": {"writing": {"disable": true}}});
        let error = choose_model(
            &task_agent(),
            &category("writing"),
            &ModelContext {
                view: Some(&view),
                ..ModelContext::default()
            },
        )
        .expect_err("disabled built-in");
        assert!(error.starts_with("Unknown category \"writing\""), "{error}");
        let listed: Vec<&str> = error
            .split_once("Available categories: ")
            .expect("list")
            .1
            .split(", ")
            .collect();
        assert_eq!(listed.len(), 9);
        assert!(!listed.contains(&"writing"));
        assert_eq!(category_description(Some(&view), "writing"), None);

        let error = choose_model(&task_agent(), &category("nope"), &ModelContext::default())
            .expect_err("unknown");
        assert!(error.contains("\"nope\""), "{error}");
        let mut sorted = builtins.clone();
        sorted.sort_unstable();
        assert!(error.ends_with(&sorted.join(", ")), "{error}");
    }

    /// delegation-defaults.md §4.5 tests 2-3 (model part).
    #[test]
    fn agent_lane_then_parent() {
        let available = vec![LUNA.to_owned()];
        let context = ModelContext {
            view: None,
            available: &available,
            parent_model: Some("p/main"),
        };
        let choice =
            choose_model(&agent("explore"), &ModelRequest::default(), &context).expect("choice");
        assert_eq!(choice.model.as_deref(), Some(LUNA));
        assert_eq!(choice.source, "agent");
        assert_eq!(choice.thinking.as_deref(), Some("low"));
        let other = vec!["z/unrelated".to_owned()];
        let choice = choose_model(
            &agent("explore"),
            &ModelRequest::default(),
            &ModelContext {
                available: &other,
                ..context.clone()
            },
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("p/main"));
        assert_eq!(choice.source, "parent");
        let mut configured = agent("explore");
        configured.models = vec!["x/y".into()];
        let choice = choose_model(&configured, &ModelRequest::default(), &context).expect("choice");
        assert_eq!(choice.model.as_deref(), Some("x/y"));
        assert_eq!(choice.source, "agent");
        let explicit = choose_model(
            &agent("explore"),
            &ModelRequest {
                explicit_model: Some("m/x"),
                ..ModelRequest::default()
            },
            &context,
        )
        .expect("choice");
        assert_eq!(explicit.model.as_deref(), Some("m/x"));
        assert_eq!(explicit.source, "explicit");
    }

    /// workflow-dag.md Delta D1 test 1 / task.md Delta D4: the parent model is the last candidate.
    #[test]
    fn parent_model_is_the_last_candidate() {
        let view = json!({"categories": {"c": {"models": ["x/unavailable"]}}});
        let available = vec!["p/main".to_owned()];
        let choice = choose_model(
            &task_agent(),
            &ModelRequest {
                category: Some("c"),
                ..ModelRequest::default()
            },
            &ModelContext {
                view: Some(&view),
                available: &available,
                parent_model: Some("p/main"),
            },
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("p/main"));
        let plan = choice.fallback.expect("plan");
        assert_eq!(plan.models, ["x/unavailable"]);
        assert_eq!(plan.parent_model.as_deref(), Some("p/main"));
        let explicit = choose_model(
            &task_agent(),
            &ModelRequest {
                explicit_model: Some("m/x"),
                ..ModelRequest::default()
            },
            &ModelContext {
                view: Some(&view),
                available: &available,
                parent_model: Some("p/main"),
            },
        )
        .expect("choice");
        assert_eq!(explicit.model.as_deref(), Some("m/x"));
        assert_eq!(explicit.fallback, None);
    }

    /// task.md Delta D4: candidates on a dropped provider are skipped.
    #[test]
    fn resolve_without_dropped_providers() {
        let plan = FallbackPlan {
            models: vec!["a/one".into(), "b/two".into(), "c/three".into()],
            parent_model: None,
            available: vec!["a/one".into(), "b/two".into(), "c/three".into()],
            reasoning: None,
        };
        assert_eq!(
            resolve_without(&plan, &["a".into()])
                .map(|c| c.0)
                .as_deref(),
            Some("b/two")
        );
        assert_eq!(
            resolve_without(&plan, &["a".into(), "b".into()])
                .map(|c| c.0)
                .as_deref(),
            Some("c/three")
        );
        assert_eq!(
            resolve_without(&plan, &["a".into(), "b".into(), "c".into()]),
            None
        );
        let same = FallbackPlan {
            models: vec!["a/one".into(), "a/two".into()],
            ..plan.clone()
        };
        assert_eq!(resolve_without(&same, &["a".into()]), None);
        let with_parent = FallbackPlan {
            parent_model: Some("p/main".into()),
            available: vec!["p/main".into()],
            ..same
        };
        assert_eq!(
            resolve_without(&with_parent, &["a".into()])
                .map(|c| c.0)
                .as_deref(),
            Some("p/main")
        );
    }

    #[test]
    fn agent_models_skip_role_selectors() {
        let mut agent = task_agent();
        agent.models = vec!["@smol".into(), "m/agent".into()];
        agent.thinking_level = Some("high".into());
        let choice = choose_model(&agent, &ModelRequest::default(), &ModelContext::default())
            .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("m/agent"));
        assert_eq!(choice.thinking.as_deref(), Some("high"));
        assert_eq!(choice.source, "agent");
    }
}
