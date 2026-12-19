//! Model choice for a delegated task: an explicit model, a category (built-in or configured) or
//! the agent's own models or lane, resolved with `maho_model_select::resolve_delegate_model`
//! (spec model-selection §5.4; built-in categories and lanes: delegation-defaults.md §4-§5).
use crate::agents::AgentDefinition;
use maho_config::allowed_providers::{
    allowed_providers, allowed_providers_refusal, is_provider_allowed,
};
use maho_config::legacy_names::canonical_category_name;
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
    /// Set when the requested category's own models are all unusable (task-integration.md §13).
    pub unavailable: Option<CategoryUnavailable>,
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
    /// Reasoning a designated model carries itself, `(model, level)`: a category `models` or
    /// `fallback_models` entry's own `reasoning`, or a lane rung's level. A fallback onto that
    /// model runs at its own level (omo #12182).
    pub rung_reasoning: Vec<(String, String)>,
}

impl FallbackPlan {
    /// The reasoning `model` carries itself.
    fn reasoning_of(&self, model: &str) -> Option<&str> {
        reasoning_in(&self.rung_reasoning, model)
    }
}

/// The reasoning `model` carries itself in a `(model, level)` list.
fn reasoning_in<'a>(rungs: &'a [(String, String)], model: &str) -> Option<&'a str> {
    rungs
        .iter()
        .find(|(candidate, _)| candidate == model)
        .map(|(_, level)| level.as_str())
}

/// The provider part of `provider/id` (`None` for a bare id).
fn provider_part(model: &str) -> Option<&str> {
    crate::credentials::split_model(model).map(|(provider, _)| provider)
}

/// Resolves `plan` again without the candidates on a `dropped_providers` provider and the
/// `dropped_models` themselves (same rules as [`choose_model`]). The parent session's model is a
/// candidate only `with_parent` (a credential failure, task.md Delta D4); a refusal scoped to one
/// model walks the designated chain alone (omo #11355). `(model, thinking)` or `None` when no
/// candidate remains; the thinking is the chosen model's own reasoning when it carries one.
pub fn resolve_without(
    plan: &FallbackPlan,
    dropped_providers: &[String],
    dropped_models: &[String],
    with_parent: bool,
) -> Option<(String, Option<String>)> {
    let keep = |model: &String| {
        provider_part(model).is_none_or(|p| !dropped_providers.iter().any(|d| d == p))
            && !dropped_models.contains(model)
    };
    let mut models: Vec<String> = plan.models.iter().filter(|m| keep(m)).cloned().collect();
    let parent = plan.parent_model.clone().filter(|m| with_parent && keep(m));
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
            let thinking = thinking_of(plan.reasoning_of(&resolved.model))
                .or(thinking_of(resolved.variant.as_deref()))
                .or(thinking_of(plan.reasoning.as_deref()));
            Some((resolved.model, thinking))
        }
        DelegateChoice::Resolved(_) => None,
        DelegateChoice::Deferred | DelegateChoice::None => parent.map(|model| {
            let thinking =
                thinking_of(plan.reasoning_of(&model)).or(thinking_of(plan.reasoning.as_deref()));
            (model, thinking)
        }),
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

const DEEP_APPEND: &str = "Carry the work through to the end on your own; do not come back with questions. In your report, state the choices you made and the evidence behind each.";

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
        name: "deep",
        description: "Longer self-directed work: the subagent investigates, implements and checks a change on its own",
        lane: "deep",
        reasoning: "medium",
        prompt_append: Some(DEEP_APPEND),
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

/// The built-in category `name` (a retired name such as `deep-high` resolves to its replacement).
pub fn builtin_category(name: &str) -> Option<&'static BuiltinCategory> {
    let name = canonical_category_name(name);
    BUILTIN_CATEGORIES
        .iter()
        .find(|category| category.name == name)
}

/// The user's `categories.<name>` entry (also when it disables the category). The loaded view
/// holds canonical names only, so a retired `name` is looked up under its replacement.
fn user_category<'a>(view: Option<&'a Value>, name: &str) -> Option<&'a Value> {
    view?.get("categories")?.get(canonical_category_name(name))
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

/// The model references of an available category, primary first (the same mapping
/// [`choose_model`] uses): the configured models, then the candidates of a built-in category's
/// lane. Empty when the category is unknown, disabled or names no model.
pub fn category_models(view: Option<&Value>, name: &str) -> Vec<String> {
    let user = user_category(view, name);
    if user.is_some_and(disabled) {
        return Vec::new();
    }
    let mut models: Vec<String> = user.map_or_else(Vec::new, |fields| {
        let (primary, fallbacks) = category_input(fields);
        primary.into_iter().chain(fallbacks).collect()
    });
    if let Some(builtin) = builtin_category(name) {
        for candidate in chain_candidates(&lane_chain(builtin.lane)) {
            if !models.contains(&candidate) {
                models.push(candidate);
            }
        }
    }
    models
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
/// `fallback_models`. Reasoning comes from the selected entry ([`entry_reasonings`]), then the
/// category's `reasoning`, then legacy `reasoningEffort`/`variant`.
fn category_input(fields: &Value) -> (Option<String>, Vec<String>) {
    let entries = fields.get("models").and_then(Value::as_array);
    if let Some(entries) = entries.filter(|entries| !entries.is_empty()) {
        let models = string_list(Some(&Value::Array(entries.clone())));
        let mut models = models.into_iter();
        return (models.next(), models.collect());
    }
    (
        fields
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned),
        string_list(fields.get("fallback_models")),
    )
}

/// `(model, reasoning)` of every entry of a category definition that carries its own `reasoning`
/// (the `models` entries, else the `fallback_models` entries).
fn entry_reasonings(fields: &Value) -> Vec<(String, String)> {
    let entries = fields
        .get("models")
        .and_then(Value::as_array)
        .filter(|entries| !entries.is_empty())
        .or_else(|| fields.get("fallback_models").and_then(Value::as_array));
    entries
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let model = entry.get("model")?.as_str()?.trim();
            let level = entry.get("reasoning")?.as_str()?;
            (!model.is_empty()).then(|| (model.to_owned(), level.to_owned()))
        })
        .collect()
}

/// Agent model references usable here: `@role` selectors (an oh-my-pi convention) are skipped.
fn usable(models: &[String]) -> Vec<String> {
    models
        .iter()
        .filter(|model| !model.starts_with('@'))
        .cloned()
        .collect()
}

/// The `exclude_models` patterns of the configuration view (task-integration.md §16).
pub fn exclude_patterns(view: Option<&Value>) -> Vec<String> {
    string_list(view.and_then(|view| view.get("exclude_models")))
}

/// Whether `text` matches `pattern`, where `*` stands for any run of characters (`/`
/// included); everything else matches literally and case-sensitively.
fn glob_matches(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(first) = parts.next() else {
        return text.is_empty();
    };
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

/// The first `exclude_models` pattern that matches the `provider/model` reference `model`.
pub fn excluded_by<'a>(patterns: &'a [String], model: &str) -> Option<&'a str> {
    patterns
        .iter()
        .find(|pattern| glob_matches(pattern, model.trim()))
        .map(String::as_str)
}

/// Removes the excluded entries from `models`; returns the removed ones in order.
fn drop_excluded(patterns: &[String], models: &mut Vec<String>) -> Vec<String> {
    let mut removed = Vec::new();
    models.retain(|model| {
        let keep = excluded_by(patterns, model).is_none();
        if !keep {
            removed.push(model.clone());
        }
        keep
    });
    removed
}

/// Removes the excluded candidates from the rungs of a lane (a rung without a remaining provider
/// goes too); returns the removed `provider/model` references in order.
fn drop_excluded_rungs(patterns: &[String], chain: &mut Vec<ChainRung>) -> Vec<String> {
    let mut removed = Vec::new();
    for rung in chain.iter_mut() {
        let model = rung.model.clone();
        rung.providers.retain(|provider| {
            let candidate = format!("{provider}/{}", transform_for(provider, &model));
            let keep = excluded_by(patterns, &candidate).is_none();
            if !keep {
                removed.push(candidate);
            }
            keep
        });
    }
    chain.retain(|rung| !rung.providers.is_empty());
    removed
}

/// Removes the providers `task.allowedProviders` does not list from the rungs of a lane (a rung
/// without a remaining provider goes too).
fn drop_unlisted_rungs(allowed: Option<&[String]>, chain: &mut Vec<ChainRung>) {
    if allowed.is_none() {
        return;
    }
    for rung in chain.iter_mut() {
        let model = rung.model.clone();
        rung.providers
            .retain(|provider| listed_provider(provider, &model, allowed));
    }
    chain.retain(|rung| !rung.providers.is_empty());
}

/// `(provider/model, level)` of every lane rung candidate that carries its own level.
fn rung_levels(chain: &[ChainRung]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for rung in chain {
        if let Some(level) = &rung.variant {
            for provider in &rung.providers {
                let candidate = format!("{provider}/{}", transform_for(provider, &rung.model));
                out.push((candidate, level.clone()));
            }
        }
    }
    out
}

/// A category (configured or built-in) whose own models all lack usable credentials, so the task
/// runs on a fallback (task-integration.md §13).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CategoryUnavailable {
    pub category: String,
    /// The category's models, in the order they were tried.
    pub attempted: Vec<String>,
    /// Providers among `attempted` without any usable model.
    pub missing_providers: Vec<String>,
    /// The model the task runs on instead (`None` = the child's own default).
    pub used_model: Option<String>,
}

/// The models a category (or, without one, the agent) lists, in order, before `exclude_models`
/// and availability are applied; `None` for an unknown or disabled category.
pub fn listed_candidates(
    agent: &AgentDefinition,
    category: Option<&str>,
    view: Option<&Value>,
) -> Option<Vec<String>> {
    let Some(category) = category.map(str::trim).filter(|c| !c.is_empty()) else {
        let mut models = usable(&agent.models);
        if models.is_empty()
            && let Some(lane) = agent.lane.as_deref()
        {
            models = chain_candidates(&lane_chain(lane));
        }
        return Some(models);
    };
    let user = user_category(view, category);
    if user.is_some_and(disabled) || (user.is_none() && builtin_category(category).is_none()) {
        return None;
    }
    Some(category_models(view, category))
}

/// Whether `model` is in the credentialed list (a bare id matches any provider's model).
pub fn is_available(available: &[String], model: &str) -> bool {
    if model.contains('/') {
        available.iter().any(|candidate| candidate == model)
    } else {
        available
            .iter()
            .any(|candidate| candidate.rsplit('/').next() == Some(model))
    }
}

/// The unavailability report for a category whose own models are all unusable, `None` when one
/// of them is usable or when availability is unknown (`available` empty).
fn category_unavailable(
    category: &str,
    attempted: &[String],
    available: &[String],
    used_model: Option<&str>,
) -> Option<CategoryUnavailable> {
    if available.is_empty()
        || attempted.is_empty()
        || attempted.iter().any(|model| is_available(available, model))
    {
        return None;
    }
    let mut missing_providers: Vec<String> = Vec::new();
    for provider in attempted.iter().filter_map(|model| provider_part(model)) {
        let usable = available
            .iter()
            .any(|candidate| provider_part(candidate) == Some(provider));
        if !usable && !missing_providers.iter().any(|known| known == provider) {
            missing_providers.push(provider.to_owned());
        }
    }
    Some(CategoryUnavailable {
        category: category.to_owned(),
        attempted: attempted.to_vec(),
        missing_providers,
        used_model: used_model.map(str::to_owned),
    })
}

/// One model of the credentialed catalog, as far as fast-tier inheritance needs it
/// (task-integration.md §10).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogModel {
    /// `provider/id`.
    pub reference: String,
    /// The catalog lists the model on the priority service tier.
    pub priority: bool,
    /// The catalog's `upstreamModelId`, when present.
    pub upstream_id: Option<String>,
}

/// Suffix of a model's priority-tier catalog sibling (an interface fact of the model catalog).
pub const FAST_SUFFIX: &str = "-fast";

/// The priority-tier sibling of `model` (`provider/id` → `provider/id-fast`) when the catalog
/// lists it on the same provider, on the priority tier, and (when it names one) with `id` as its
/// upstream model.
pub fn fast_sibling(model: &str, catalog: &[CatalogModel]) -> Option<String> {
    let (provider, id) = crate::credentials::split_model(model)?;
    if id.ends_with(FAST_SUFFIX) {
        return None;
    }
    let sibling = format!("{provider}/{id}{FAST_SUFFIX}");
    catalog
        .iter()
        .find(|entry| {
            entry.reference == sibling
                && entry.priority
                && entry
                    .upstream_id
                    .as_deref()
                    .is_none_or(|upstream| upstream == id)
        })
        .map(|entry| entry.reference.clone())
}

/// Moves a category- or agent-chosen model, and each fallback candidate independently, to its
/// priority-tier sibling (the parent runs in fast mode). An explicit model is kept literally
/// (owner decision Q4). Returns whether the chosen model changed.
pub fn inherit_fast_tier(choice: &mut ModelChoice, catalog: &[CatalogModel]) -> bool {
    if choice.source.starts_with("explicit") {
        return false;
    }
    if let Some(plan) = &mut choice.fallback {
        for model in plan.models.iter_mut().chain(plan.parent_model.iter_mut()) {
            if let Some(sibling) = fast_sibling(model, catalog) {
                if !plan.available.contains(&sibling) {
                    plan.available.push(sibling.clone());
                }
                for (rung, _) in &mut plan.rung_reasoning {
                    if rung == model {
                        rung.clone_from(&sibling);
                    }
                }
                *model = sibling;
            }
        }
    }
    let Some(sibling) = choice
        .model
        .as_deref()
        .and_then(|model| fast_sibling(model, catalog))
    else {
        return false;
    };
    choice.model = Some(sibling);
    choice.source = format!("{} (fast)", choice.source);
    true
}

/// Chooses the model, thinking level and category extras for one task.
///
/// Models matching `exclude_models` (task-integration.md §16) are never chosen: an excluded
/// explicit model is an error, excluded category/agent candidates and an excluded parent model are
/// skipped, and a choice with every candidate excluded is an error. Under `task.allowedProviders`
/// (omo #16403) the chosen model and every fallback candidate are on a listed provider; an
/// unlisted explicit model, a chain with no listed model and an empty list are refused.
///
/// # Errors
/// An unknown or disabled category (the message lists the available ones), an excluded explicit
/// model, every candidate excluded, or no model allowed by `task.allowedProviders`.
pub fn choose_model(
    agent: &AgentDefinition,
    request: &ModelRequest<'_>,
    context: &ModelContext<'_>,
) -> Result<ModelChoice, String> {
    choose_model_under(agent, request, context, allowed_providers(context.view))
}

/// [`choose_model`] under `allowed`, the `task.allowedProviders` the caller resolved itself: a
/// running session's list can be stricter than the one its configuration view carries.
pub(crate) fn choose_model_under(
    agent: &AgentDefinition,
    request: &ModelRequest<'_>,
    context: &ModelContext<'_>,
    allowed: Option<Vec<String>>,
) -> Result<ModelChoice, String> {
    let Some(allowed) = allowed else {
        return choose_within(agent, request, context, None);
    };
    let listed = Some(allowed.as_slice());
    let choice = choose_within(agent, request, context, listed)?;
    let model = choice.model.clone();
    match model.as_deref() {
        Some(model) if is_provider_allowed(model, listed) => Ok(choice),
        Some(model) => Err(allowed_providers_refusal(model, &allowed)),
        None => {
            // Nothing listed is left: name the route the child would otherwise have taken.
            let route = choose_within(agent, request, context, None)
                .ok()
                .and_then(|choice| choice.model)
                .filter(|model| !is_provider_allowed(model, listed))
                .unwrap_or_default();
            Err(allowed_providers_refusal(&route, &allowed))
        }
    }
}

/// Whether `provider` serves `model` under the allowlist (`None` = no allowlist).
fn listed_provider(provider: &str, model: &str, allowed: Option<&[String]>) -> bool {
    is_provider_allowed(&format!("{provider}/{model}"), allowed)
}

/// [`choose_model`] with the candidates held to `allowed` (`task.allowedProviders`): an unlisted
/// provider is skipped like one without a login, and an unlisted explicit model is refused.
fn choose_within(
    agent: &AgentDefinition,
    request: &ModelRequest<'_>,
    context: &ModelContext<'_>,
    allowed: Option<&[String]>,
) -> Result<ModelChoice, String> {
    let exclude = exclude_patterns(context.view);
    let requested_parent = context.parent_model.filter(|p| !p.trim().is_empty());
    let parent_excluded = requested_parent.and_then(|p| excluded_by(&exclude, p));
    let parent = requested_parent
        .filter(|_| parent_excluded.is_none())
        .filter(|p| is_provider_allowed(p, allowed));
    let mut choice = ModelChoice::default();
    let mut input = DelegateInput {
        available: context.available.to_vec(),
        system_default: parent.map(str::to_owned),
        has_model_cache: !context.available.is_empty(),
        ..DelegateInput::default()
    };
    let mut reasoning = None;
    let mut rung_reasoning: Vec<(String, String)> = Vec::new();
    let mut excluded: Vec<String> = Vec::new();
    // The requested category and the candidates it tried, for the unavailability report.
    let mut tried: Option<(String, Vec<String>)> = None;
    if let Some(model) = request.explicit_model.filter(|m| !m.trim().is_empty()) {
        let model = model.trim();
        if let Some(pattern) = excluded_by(&exclude, model) {
            return Err(format!(
                "Model \"{model}\" is excluded by the exclude_models pattern \"{pattern}\"; pick another model"
            ));
        }
        if let Some(list) = allowed
            && !is_provider_allowed(model, allowed)
        {
            return Err(allowed_providers_refusal(model, list));
        }
        input.user_model = Some(model.to_owned());
        choice.source = "explicit".into();
    } else if let Some(category) = request.category.filter(|c| !c.trim().is_empty()) {
        // A retired name (`deep-low`, `deep-high`) runs as its replacement (omo #16627).
        let category = canonical_category_name(category.trim());
        let user = user_category(context.view, category);
        let builtin = builtin_category(category);
        if user.is_some_and(disabled) || (user.is_none() && builtin.is_none()) {
            return Err(unknown_category(context.view, category));
        }
        if let Some(fields) = user {
            let (user_model, fallbacks) = category_input(fields);
            rung_reasoning = entry_reasonings(fields);
            let mut models: Vec<String> = user_model.into_iter().chain(fallbacks).collect();
            excluded = drop_excluded(&exclude, &mut models);
            models.retain(|model| is_provider_allowed(model, allowed));
            let mut models = models.into_iter();
            input.user_model = models.next();
            input.user_fallbacks = models.collect();
            reasoning = fields
                .get("reasoning")
                .and_then(Value::as_str)
                .map(str::to_owned)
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
            excluded.extend(drop_excluded_rungs(&exclude, &mut input.chain));
            drop_unlisted_rungs(allowed, &mut input.chain);
            if reasoning.is_none() {
                reasoning = Some(builtin.reasoning.to_owned());
            }
            if choice.prompt_append.is_none() {
                choice.prompt_append = builtin.prompt_append.map(str::to_owned);
            }
        }
        let mut attempted = category_models(context.view, category);
        attempted.retain(|model| {
            excluded_by(&exclude, model).is_none() && is_provider_allowed(model, allowed)
        });
        tried = Some((category.to_owned(), attempted));
        choice.source = format!("category:{category}");
    } else {
        let mut models = usable(&agent.models);
        excluded = drop_excluded(&exclude, &mut models);
        models.retain(|model| is_provider_allowed(model, allowed));
        let mut models = models.into_iter();
        input.user_model = models.next();
        input.user_fallbacks = models.collect();
        if input.user_model.is_none()
            && let Some(lane) = agent.lane.as_deref()
        {
            input.chain = lane_chain(lane);
            excluded.extend(drop_excluded_rungs(&exclude, &mut input.chain));
            drop_unlisted_rungs(allowed, &mut input.chain);
        }
        choice.source = if input.user_model.is_some() || !input.chain.is_empty() {
            "agent".into()
        } else {
            "parent".into()
        };
    }
    if input.user_model.is_none() && input.chain.is_empty() && parent.is_none() {
        if let Some(pattern) = parent_excluded {
            excluded.extend(requested_parent.map(str::to_owned));
            return Err(format!(
                "Every candidate model is excluded by exclude_models (\"{pattern}\" and others): {}",
                excluded.join(", ")
            ));
        }
        if !excluded.is_empty() {
            return Err(format!(
                "Every candidate model is excluded by exclude_models: {}",
                excluded.join(", ")
            ));
        }
    }
    // The agent's own level outranks the category's default and every rung's own level: the
    // gate reviewer runs `deep` at high (omo e08804d330 gate-reviewer `variant`).
    let agent_level = agent.thinking_level.clone();
    let mut plan_reasoning = rung_reasoning.clone();
    if agent_level.is_some() {
        reasoning.clone_from(&agent_level);
        rung_reasoning.clear();
        plan_reasoning.clear();
    } else {
        // A lane rung's own level gives way to the category's at the first choice and carries
        // over to a fallback onto that rung (omo 606fbe143b).
        plan_reasoning.extend(rung_levels(&input.chain));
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
        if let Some(parent) = parent
            && input.user_model.is_some()
            && input.user_model.as_deref() != Some(parent)
            && !input.user_fallbacks.iter().any(|m| m == parent)
        {
            input.user_fallbacks.push(parent.to_owned());
        }
        choice.fallback = Some(FallbackPlan {
            models,
            parent_model: parent.map(str::to_owned),
            available: context.available.to_vec(),
            reasoning: reasoning.clone(),
            rung_reasoning: plan_reasoning,
        });
    }
    let resolved = resolve_delegate_model(&input);
    match resolved {
        DelegateChoice::Resolved(resolved) => {
            // Without a user model, a result outside the chain and the user fallbacks is the
            // parent session's model (delegation-defaults.md §5.3 step 5).
            let is_parent =
                input.user_model.is_none() && resolved.rung.is_none() && !resolved.from_fallback;
            let fell_back = match resolved.rung {
                Some(index) => index > 0,
                None => resolved.from_fallback,
            };
            if is_parent {
                choice.source = "parent".into();
                choice.fallback = None;
            } else if fell_back {
                choice.source = format!("{} (fallback)", choice.source);
            }
            choice.thinking = thinking_of(reasoning_in(&rung_reasoning, &resolved.model))
                .or(thinking_of(resolved.variant.as_deref()))
                .or(thinking_of(reasoning.as_deref()));
            choice.model = Some(resolved.model);
        }
        DelegateChoice::Deferred | DelegateChoice::None => {
            choice.model = parent.map(str::to_owned);
            if choice.model.is_none() && (parent_excluded.is_some() || allowed.is_some()) {
                // Never fall back to an excluded or unlisted parent: the first remaining
                // candidate runs.
                choice.model = input
                    .user_model
                    .clone()
                    .or_else(|| chain_candidates(&input.chain).into_iter().next());
            }
            choice.thinking = thinking_of(reasoning.as_deref());
            choice.source = "parent".into();
            choice.fallback = None;
        }
    }
    if let Some((category, attempted)) = tried {
        choice.unavailable = category_unavailable(
            &category,
            &attempted,
            context.available,
            choice.model.as_deref(),
        );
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
        assert_eq!(
            choice.thinking, None,
            "b/two carries no level, and the first entry's is not the category's"
        );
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

    /// omo #16627: the retired split names run as `deep`, with a user `deep` entry layered on.
    #[test]
    fn retired_deep_names_run_as_deep() {
        let view = json!({"categories": {"deep": {"models": ["u/m"]}}});
        let context = ModelContext {
            view: Some(&view),
            available: &[],
            parent_model: Some("p/main"),
        };
        for name in ["deep-low", "deep-high", "deep"] {
            let choice = choose_model(&task_agent(), &category(name), &context).expect(name);
            assert_eq!(choice.source, "category:deep", "{name}");
            assert_eq!(choice.model.as_deref(), Some("u/m"), "{name}");
            assert_eq!(choice.thinking.as_deref(), Some("medium"), "{name}");
        }
        assert_eq!(builtin_category("deep-high").map(|c| c.name), Some("deep"));
        assert_eq!(
            category_models(Some(&view), "deep-low")
                .first()
                .map(String::as_str),
            Some("u/m")
        );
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
                "deep",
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
        assert_eq!(category_names(Some(&mine)).len(), 10);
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
        assert_eq!(listed.len(), builtins.len() - 1);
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
            rung_reasoning: Vec::new(),
        };
        assert_eq!(
            resolve_without(&plan, &["a".into()], &[], true)
                .map(|c| c.0)
                .as_deref(),
            Some("b/two")
        );
        assert_eq!(
            resolve_without(&plan, &["a".into(), "b".into()], &[], true)
                .map(|c| c.0)
                .as_deref(),
            Some("c/three")
        );
        assert_eq!(
            resolve_without(&plan, &["a".into(), "b".into(), "c".into()], &[], true),
            None
        );
        let same = FallbackPlan {
            models: vec!["a/one".into(), "a/two".into()],
            ..plan.clone()
        };
        assert_eq!(resolve_without(&same, &["a".into()], &[], true), None);
        let with_parent = FallbackPlan {
            parent_model: Some("p/main".into()),
            available: vec!["p/main".into()],
            ..same
        };
        assert_eq!(
            resolve_without(&with_parent, &["a".into()], &[], true)
                .map(|c| c.0)
                .as_deref(),
            Some("p/main")
        );
        // A refusal scoped to one model never moves to the parent session's model.
        assert_eq!(
            resolve_without(&with_parent, &["a".into()], &[], false),
            None
        );
    }

    /// omo #11355 / #12182: a model-scoped refusal drops that one model, so a same-provider
    /// sibling takes over, and the next rung runs at its own configured reasoning.
    #[test]
    fn fallback_moves_to_the_next_rung_with_its_own_reasoning() {
        let view = json!({"categories": {"c": {
            "models": [
                {"model": "a/one", "reasoning": "high"},
                {"model": "a/two", "reasoning": "low"},
                "b/three"
            ],
            "reasoning": "medium"
        }}});
        let available: Vec<String> = ["a/one", "a/two", "b/three"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let choice = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &available, None),
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("a/one"));
        assert_eq!(choice.thinking.as_deref(), Some("high"));
        let plan = choice.fallback.expect("plan");
        assert_eq!(
            resolve_without(&plan, &[], &["a/one".into()], false),
            Some(("a/two".into(), Some("low".into())))
        );
        // A rung without its own level keeps the category's default, not the first rung's.
        assert_eq!(
            resolve_without(&plan, &[], &["a/one".into(), "a/two".into()], false),
            Some(("b/three".into(), Some("medium".into())))
        );
        assert_eq!(
            resolve_without(
                &plan,
                &[],
                &["a/one".into(), "a/two".into(), "b/three".into()],
                false
            ),
            None
        );
        // The first choice already runs a rung at its own level when an earlier one is missing.
        let only_two = vec!["a/two".to_owned()];
        let choice = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &only_two, None),
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("a/two"));
        assert_eq!(choice.thinking.as_deref(), Some("low"));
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

    fn category_view(models: Value) -> Value {
        json!({"categories": {"c": {"models": models}}})
    }

    fn by_category<'a>(
        view: &'a Value,
        available: &'a [String],
        parent: Option<&'a str>,
    ) -> ModelContext<'a> {
        ModelContext {
            view: Some(view),
            available,
            parent_model: parent,
        }
    }

    fn category_request() -> ModelRequest<'static> {
        ModelRequest {
            category: Some("c"),
            ..ModelRequest::default()
        }
    }

    #[test]
    fn glob_patterns_match_whole_references() {
        assert!(glob_matches("deepseek/*", "deepseek/a"));
        assert!(glob_matches("*", "x/y"));
        assert!(glob_matches("*/mini*", "openai/gpt/mini-2"));
        assert!(glob_matches("x/b", "x/b"));
        assert!(!glob_matches("x/b", "x/bb"));
        assert!(!glob_matches("X/*", "x/b"));
        assert!(!glob_matches("a*c", "ab"));
    }

    /// task-integration.md §16 test 5: an excluded category model is skipped.
    #[test]
    fn excluded_category_models_are_skipped() {
        let mut view = category_view(json!(["deepseek/a", "x/b"]));
        view["exclude_models"] = json!(["deepseek/*"]);
        let available = vec!["deepseek/a".to_owned(), "x/b".to_owned()];
        let choice = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &available, None),
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("x/b"));
        assert_eq!(choice.fallback.expect("plan").models, ["x/b"]);
    }

    /// task-integration.md §16 test 6: an excluded explicit model is an error naming it.
    #[test]
    fn excluded_explicit_model_is_an_error() {
        let view = json!({"exclude_models": ["x/b"]});
        let error = choose_model(
            &task_agent(),
            &ModelRequest {
                explicit_model: Some("x/b"),
                ..ModelRequest::default()
            },
            &ModelContext {
                view: Some(&view),
                ..ModelContext::default()
            },
        )
        .expect_err("excluded");
        assert!(error.contains("x/b"), "{error}");
    }

    /// omo #16403: an unlisted provider is skipped and kept out of the fallback plan.
    #[test]
    fn allowed_providers_filter_the_model_and_every_fallback() {
        let mut view = category_view(json!(["x/a", "y/b", "z/c"]));
        view["task"] = json!({"allowedProviders": ["y", "z"]});
        let available: Vec<String> = ["x/a", "y/b", "z/c", "p/main"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let choice = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &available, Some("p/main")),
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("y/b"));
        let plan = choice.fallback.expect("plan");
        assert_eq!(plan.models, ["y/b", "z/c"]);
        assert_eq!(
            plan.parent_model, None,
            "the unlisted parent is no candidate"
        );
    }

    /// omo #16403: an unlisted explicit model, a chain with nothing listed and an empty list are
    /// refused with the provider, the model and the setting named.
    #[test]
    fn allowed_providers_refuse_what_they_do_not_list() {
        let view = json!({"task": {"allowedProviders": ["y"]}});
        let error = choose_model(
            &task_agent(),
            &ModelRequest {
                explicit_model: Some("x/b"),
                ..ModelRequest::default()
            },
            &ModelContext {
                view: Some(&view),
                ..ModelContext::default()
            },
        )
        .expect_err("unlisted explicit model");
        assert_eq!(
            error,
            allowed_providers_refusal("x/b", &["y".to_owned()]),
            "{error}"
        );
        let mut view = category_view(json!(["x/a"]));
        view["task"] = json!({"allowedProviders": ["y"]});
        let available = vec!["x/a".to_owned(), "p/main".to_owned()];
        let error = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &available, Some("p/main")),
        )
        .expect_err("nothing listed");
        assert!(error.contains("task.allowedProviders"), "{error}");
        assert!(error.contains("\"x/a\""), "{error}");
        view["task"] = json!({"allowedProviders": []});
        let error = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &available, Some("p/main")),
        )
        .expect_err("an empty list allows none");
        assert!(error.contains("no provider"), "{error}");
    }

    /// task-integration.md §16: every candidate excluded, parent included, is an error rather
    /// than a silent fallback to the excluded parent.
    #[test]
    fn all_candidates_excluded_is_an_error() {
        let mut view = category_view(json!(["x/a"]));
        view["exclude_models"] = json!(["x/*", "p/*"]);
        let available = vec!["x/a".to_owned(), "p/main".to_owned()];
        let error = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &available, Some("p/main")),
        )
        .expect_err("all excluded");
        assert!(error.contains("x/a") && error.contains("p/main"), "{error}");
        // An excluded parent is never the last candidate.
        let mut view = category_view(json!(["x/a"]));
        view["exclude_models"] = json!(["p/*"]);
        let choice = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &available, Some("p/main")),
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("x/a"));
        assert_eq!(choice.fallback.expect("plan").parent_model, None);
    }

    /// task-integration.md §13 test 1: the category's only model lacks credentials, so the
    /// task runs on the parent model and the choice reports why.
    #[test]
    fn unusable_category_is_reported() {
        let view = category_view(json!(["x/a"]));
        let available = vec!["y/b".to_owned()];
        let choice = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &available, Some("y/b")),
        )
        .expect("choice");
        assert_eq!(choice.model.as_deref(), Some("y/b"));
        let report = choice.unavailable.expect("report");
        assert_eq!(report.category, "c");
        assert_eq!(report.attempted, ["x/a"]);
        assert_eq!(report.missing_providers, ["x"]);
        assert_eq!(report.used_model.as_deref(), Some("y/b"));
    }

    /// task-integration.md §13 test 5: a usable first model produces no report; unknown
    /// availability produces none either.
    #[test]
    fn usable_category_is_not_reported() {
        let view = category_view(json!(["x/a", "z/c"]));
        let available = vec!["x/a".to_owned()];
        let choice = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &available, Some("y/b")),
        )
        .expect("choice");
        assert_eq!(choice.unavailable, None);
        let unknown = choose_model(
            &task_agent(),
            &category_request(),
            &by_category(&view, &[], Some("y/b")),
        )
        .expect("choice");
        assert_eq!(unknown.unavailable, None);
    }

    fn catalog(entries: &[(&str, bool, Option<&str>)]) -> Vec<CatalogModel> {
        entries
            .iter()
            .map(|(reference, priority, upstream)| CatalogModel {
                reference: (*reference).to_owned(),
                priority: *priority,
                upstream_id: upstream.map(str::to_owned),
            })
            .collect()
    }

    fn category_choice_on(model: &str) -> ModelChoice {
        ModelChoice {
            model: Some(model.to_owned()),
            source: "category:c".into(),
            ..ModelChoice::default()
        }
    }

    /// task-integration.md §10 tests 1-5.
    #[test]
    fn fast_tier_moves_to_the_priority_sibling() {
        let fast = catalog(&[("p/m", false, None), ("p/m-fast", true, Some("m"))]);
        let mut choice = category_choice_on("p/m");
        assert!(inherit_fast_tier(&mut choice, &fast));
        assert_eq!(choice.model.as_deref(), Some("p/m-fast"));
        assert_eq!(choice.source, "category:c (fast)");

        let other = catalog(&[("p/m-fast", true, Some("other"))]);
        let mut choice = category_choice_on("p/m");
        assert!(!inherit_fast_tier(&mut choice, &other));
        assert_eq!(choice.model.as_deref(), Some("p/m"));

        // Parent not in fast mode: the caller passes no catalog.
        let mut choice = category_choice_on("p/m");
        assert!(!inherit_fast_tier(&mut choice, &[]));
        assert_eq!(choice.model.as_deref(), Some("p/m"));

        let mut choice = category_choice_on("p/m-fast");
        assert!(!inherit_fast_tier(&mut choice, &fast));
        assert_eq!(choice.model.as_deref(), Some("p/m-fast"));

        // A sibling outside the credentialed catalog is not used.
        let credentialed = catalog(&[("p/m", false, None)]);
        let mut choice = category_choice_on("p/m");
        assert!(!inherit_fast_tier(&mut choice, &credentialed));
        assert_eq!(choice.model.as_deref(), Some("p/m"));
    }

    /// Owner decision Q4: an explicit model is respected literally; fallback candidates map
    /// independently.
    #[test]
    fn fast_tier_keeps_explicit_models_and_maps_fallbacks() {
        let fast = catalog(&[("p/m-fast", true, None), ("q/n-fast", true, Some("n"))]);
        let mut explicit = ModelChoice {
            model: Some("p/m".into()),
            source: "explicit".into(),
            ..ModelChoice::default()
        };
        assert!(!inherit_fast_tier(&mut explicit, &fast));
        assert_eq!(explicit.model.as_deref(), Some("p/m"));
        let mut choice = category_choice_on("p/m");
        choice.fallback = Some(FallbackPlan {
            models: vec!["p/m".into(), "q/n".into(), "r/o".into()],
            parent_model: None,
            available: vec!["p/m".into(), "q/n".into(), "r/o".into()],
            reasoning: None,
            rung_reasoning: vec![("q/n".into(), "high".into())],
        });
        assert!(inherit_fast_tier(&mut choice, &fast));
        let plan = choice.fallback.expect("plan");
        assert_eq!(plan.models, ["p/m-fast", "q/n-fast", "r/o"]);
        assert_eq!(plan.reasoning_of("q/n-fast"), Some("high"));
        assert!(plan.available.contains(&"q/n-fast".to_owned()));
    }

    /// omo 606fbe143b: a lane rung's own level is kept for a fallback onto it, and
    /// `task.allowedProviders` removes unlisted providers from a lane, emptied rungs included.
    #[test]
    fn lane_rungs_keep_their_level_and_lose_unlisted_providers() {
        let rung = |providers: &[&str], model: &str, variant: Option<&str>| ChainRung {
            providers: providers.iter().map(|p| (*p).to_owned()).collect(),
            model: model.to_owned(),
            variant: variant.map(str::to_owned),
        };
        let chain = vec![
            rung(&["a", "b"], "m", Some("high")),
            rung(&["c"], "n", None),
        ];
        assert_eq!(
            rung_levels(&chain),
            [
                (format!("a/{}", transform_for("a", "m")), "high".to_owned()),
                (format!("b/{}", transform_for("b", "m")), "high".to_owned())
            ]
        );
        let mut unlisted = chain.clone();
        drop_unlisted_rungs(None, &mut unlisted);
        assert_eq!(unlisted, chain, "no list keeps every rung");
        drop_unlisted_rungs(Some(&["b".to_owned()]), &mut unlisted);
        assert_eq!(unlisted, [rung(&["b"], "m", Some("high"))]);
    }

    /// omo e08804d330: the gate reviewer runs `deep` at its own high level, on the first choice
    /// and on every fallback rung, over the category's and the rungs' own levels.
    #[test]
    fn the_gate_reviewer_runs_deep_at_its_own_level() {
        let view = json!({"categories": {"deep": {
            "models": [{"model": "u/m", "reasoning": "low"}, "v/n"]
        }}});
        let context = ModelContext {
            view: Some(&view),
            available: &[],
            parent_model: Some("p/main"),
        };
        let reviewer = agent("gate-reviewer");
        assert!(!reviewer.read_only);
        let choice = choose_model(&reviewer, &category("deep"), &context).expect("choice");
        assert_eq!(choice.model.as_deref(), Some("u/m"));
        assert_eq!(choice.thinking.as_deref(), Some("high"));
        let plan = choice.fallback.expect("plan");
        assert_eq!(
            resolve_without(&plan, &[], &["u/m".into()], false),
            Some(("v/n".into(), Some("high".into())))
        );
        let worker = choose_model(&task_agent(), &category("deep"), &context).expect("choice");
        assert_eq!(worker.thinking.as_deref(), Some("low"));
        let plan = worker.fallback.expect("plan");
        assert_eq!(
            resolve_without(&plan, &[], &["u/m".into()], false),
            Some(("v/n".into(), Some("medium".into())))
        );
    }

    /// With `task.allowedProviders` set and the parent session's model unlisted, a cold cache runs
    /// the first listed lane candidate rather than no model.
    #[test]
    fn an_unlisted_parent_leaves_the_first_listed_lane_candidate() {
        let lane = builtin_category("quick").expect("quick").lane;
        let first = chain_candidates(&lane_chain(lane))
            .into_iter()
            .next()
            .expect("candidate");
        let (provider, _) = crate::credentials::split_model(&first).expect("provider/model");
        let view = json!({"task": {"allowedProviders": [provider]}});
        let choice = choose_model(
            &task_agent(),
            &category("quick"),
            &ModelContext {
                view: Some(&view),
                available: &[],
                parent_model: Some("zz/unlisted"),
            },
        )
        .expect("a listed candidate runs");
        assert_eq!(choice.model.as_deref(), Some(first.as_str()));
    }
}
