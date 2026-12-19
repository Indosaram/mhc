//! `task.allowedProviders` (omo #10378, #16403): an opt-in delegation allowlist. Unset keeps
//! today's behavior. Set, a task child may run only on a model whose provider - the text before
//! the first `/` of `provider/model` - is listed; a gateway-style id such as
//! `opengateway/deepseek/deepseek-v4-pro` routes to `opengateway`, never to `deepseek`. Every
//! other route is refused, a model that names no provider included, since its route cannot be
//! proven.
//!
//! Layers only narrow it: the effective list is the intersection of every layer, harness block
//! and active profile that sets it. A value that is not a list of provider ids allows no provider
//! until it is fixed, and an empty list allows none. A reload keeps the stricter of the list a
//! session has and the one it just read ([`stricter_allowed_providers`]).

use crate::load::{Harness, Layer};
use serde_json::Value;

/// The setting's name in messages.
pub const ALLOWED_PROVIDERS_SETTING: &str = "task.allowedProviders";

/// The key inside the `task` section.
pub const ALLOWED_PROVIDERS_KEY: &str = "allowedProviders";

/// The provider a `provider/model` reference routes to; "" when it names none.
fn model_provider(model: &str) -> &str {
    match model.find('/') {
        Some(slash) if slash > 0 => model[..slash].trim(),
        _ => "",
    }
}

/// The provider `model` routes to when the allowlist keeps it out ("" for a model naming none);
/// `None` when allowed.
pub fn disallowed_provider(model: &str, allowed: Option<&[String]>) -> Option<String> {
    let allowed = allowed?;
    let provider = model_provider(model);
    let listed = !provider.is_empty() && allowed.iter().any(|entry| entry.trim() == provider);
    (!listed).then(|| provider.to_owned())
}

/// Whether `model` may run under the allowlist (`None` = no allowlist).
pub fn is_provider_allowed(model: &str, allowed: Option<&[String]>) -> bool {
    disallowed_provider(model, allowed).is_none()
}

/// The refusal a caller reports: the disallowed provider, the model and the setting, with what
/// the setting allows. `model` is "" when the task resolved no model at all.
pub fn allowed_providers_refusal(model: &str, allowed: &[String]) -> String {
    let provider = model_provider(model);
    let listed = if allowed.is_empty() {
        "no provider".to_owned()
    } else {
        allowed
            .iter()
            .map(|entry| format!("\"{entry}\""))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if model.is_empty() {
        format!(
            "This task resolved no explicit model, so {ALLOWED_PROVIDERS_SETTING} in omo.jsonc (allowing {listed}) cannot prove its provider; the task was refused."
        )
    } else if provider.is_empty() {
        format!(
            "Model \"{model}\" names no provider, so {ALLOWED_PROVIDERS_SETTING} in omo.jsonc (allowing {listed}) refuses it."
        )
    } else {
        format!(
            "Provider \"{provider}\" (model \"{model}\") is not in {ALLOWED_PROVIDERS_SETTING} in omo.jsonc (allowing {listed}); the task was refused."
        )
    }
}

/// The provider ids of one `allowedProviders` value: `None` for a malformed value (not a list of
/// non-empty strings), which allows no provider.
fn provider_ids(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        })
        .collect()
}

/// The allowlist of a configuration view (`view.task.allowedProviders`): `None` when unset, an
/// empty list (allowing none) when it is not a list of provider ids.
pub fn allowed_providers(view: Option<&Value>) -> Option<Vec<String>> {
    let value = view?.get("task")?.get(ALLOWED_PROVIDERS_KEY)?;
    Some(provider_ids(value).unwrap_or_default())
}

/// The stricter of the allowlist a session `kept` and the one a reload of the configuration
/// yielded (omo `stricterAllowedProviders`, #16403): their intersection in the kept list's order,
/// or the one list when only one sets it. A reload can narrow what delegated children may run on
/// and never widen it, and a malformed value saved mid-session (read as an empty list, which a
/// fresh load treats as allowing no provider) holds a session that started without a list too.
pub fn stricter_allowed_providers(
    kept: Option<&[String]>,
    reloaded: Option<&[String]>,
) -> Option<Vec<String>> {
    match (kept, reloaded) {
        (Some(kept), Some(reloaded)) => Some(
            kept.iter()
                .filter(|provider| reloaded.contains(provider))
                .cloned()
                .collect(),
        ),
        (Some(only), None) | (None, Some(only)) => Some(only.to_vec()),
        (None, None) => None,
    }
}

/// The scopes of one document that may set `task`: the root, its `[harness]` blocks and every
/// profile body with its own `[harness]` blocks, as dotted path prefixes.
fn task_scopes(document: &mut Value) -> Vec<(String, &mut Value)> {
    fn with_blocks<'a>(prefix: &str, scope: &'a mut Value, out: &mut Vec<(String, &'a mut Value)>) {
        let Value::Object(map) = scope else {
            return;
        };
        let mut blocks = Vec::new();
        let mut profiles = None;
        let mut task = None;
        for (key, value) in map.iter_mut() {
            if key == "task" {
                task = Some(value);
            } else if key.starts_with('[') && key.ends_with(']') {
                blocks.push((key.clone(), value));
            } else if key == "profiles" && prefix.is_empty() {
                profiles = Some(value);
            }
        }
        if let Some(task) = task {
            out.push((join(prefix, "task"), task));
        }
        for (key, block) in blocks {
            if let Some(task) = block.get_mut("task") {
                out.push((join(&join(prefix, &key), "task"), task));
            }
        }
        if let Some(Value::Object(profiles)) = profiles {
            for (name, body) in profiles.iter_mut() {
                with_blocks(&join("profiles", name), body, out);
            }
        }
    }
    let mut out = Vec::new();
    with_blocks("", document, &mut out);
    out
}

fn join(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

/// Replaces every malformed `task.allowedProviders` of one layer (root, harness blocks, profiles)
/// with an empty list, so the layer allows no provider until the value is fixed instead of losing
/// the key to validation and allowing every provider. Returns the dotted paths replaced.
pub fn fail_closed_allowed_providers(document: &mut Value) -> Vec<String> {
    let mut replaced = Vec::new();
    for (path, task) in task_scopes(document) {
        let Some(value) = task.get_mut(ALLOWED_PROVIDERS_KEY) else {
            continue;
        };
        if provider_ids(value).is_none() {
            *value = Value::Array(Vec::new());
            replaced.push(join(&path, ALLOWED_PROVIDERS_KEY));
        }
    }
    replaced
}

/// The effective allowlist across `layers`: the intersection of every list set at a layer's root,
/// in its harness blocks and in the active `profile` (with its harness blocks), in the order of
/// the first list. `None` when no scope sets it.
pub fn collect_allowed_providers(
    layers: &[Layer],
    harness: &Harness,
    profile: Option<&str>,
) -> Option<Vec<String>> {
    let blocks = crate::skills::harness_blocks(harness);
    let mut effective: Option<Vec<String>> = None;
    let mut narrow = |container: &Value| {
        let mut scopes = vec![container];
        for block in &blocks {
            if let Some(inner) = container.get(block.as_str()) {
                scopes.push(inner);
            }
        }
        for scope in scopes {
            let Some(value) = scope
                .get("task")
                .and_then(|task| task.get(ALLOWED_PROVIDERS_KEY))
            else {
                continue;
            };
            let ids = provider_ids(value).unwrap_or_default();
            effective = Some(match effective.take() {
                None => {
                    let mut first: Vec<String> = Vec::new();
                    for id in ids {
                        if !first.contains(&id) {
                            first.push(id);
                        }
                    }
                    first
                }
                Some(current) => current.into_iter().filter(|id| ids.contains(id)).collect(),
            });
        }
    };
    for layer in layers {
        narrow(&layer.value);
        if let Some(name) = profile
            && let Some(body) = layer.value.get("profiles").and_then(|p| p.get(name))
        {
            narrow(body);
        }
    }
    effective
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn list(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn provider_is_the_text_before_the_first_slash() {
        let allowed = list(&["opengateway"]);
        let allowed = Some(allowed.as_slice());
        assert!(is_provider_allowed(
            "opengateway/deepseek/deepseek-v4-pro",
            allowed
        ));
        assert_eq!(
            disallowed_provider("deepseek/deepseek-v4-pro", allowed).as_deref(),
            Some("deepseek")
        );
        assert_eq!(
            disallowed_provider("bare-model", allowed).as_deref(),
            Some("")
        );
        assert!(is_provider_allowed("anything/x", None));
        assert!(!is_provider_allowed(
            "opengateway/x",
            Some(&[] as &[String])
        ));
    }

    #[test]
    fn refusals_name_the_provider_model_and_setting() {
        let allowed = list(&["a", "b"]);
        let refusal = allowed_providers_refusal("c/m", &allowed);
        assert!(refusal.contains("\"c\""), "{refusal}");
        assert!(refusal.contains("\"c/m\""), "{refusal}");
        assert!(refusal.contains(ALLOWED_PROVIDERS_SETTING), "{refusal}");
        assert!(refusal.contains("\"a\", \"b\""), "{refusal}");
        assert!(allowed_providers_refusal("c/m", &[]).contains("no provider"));
        assert_ne!(
            allowed_providers_refusal("", &allowed),
            allowed_providers_refusal("m", &allowed)
        );
    }

    #[test]
    fn a_reload_keeps_the_stricter_list() {
        let (wide, other, narrow) = (list(&["a", "b"]), list(&["b", "c"]), list(&["a"]));
        let (wide, other, narrow) = (wide.as_slice(), other.as_slice(), narrow.as_slice());
        // Both set: the intersection, in the order of the list the session kept.
        assert_eq!(
            stricter_allowed_providers(Some(wide), Some(other)),
            Some(list(&["b"]))
        );
        assert_eq!(
            stricter_allowed_providers(Some(other), Some(wide)),
            Some(list(&["b"]))
        );
        // A reload that lists more never widens the list the session has.
        assert_eq!(
            stricter_allowed_providers(Some(narrow), Some(wide)),
            Some(list(&["a"]))
        );
        // A reload that sets none keeps the list; a session without one takes the reload's.
        assert_eq!(
            stricter_allowed_providers(Some(wide), None),
            Some(wide.to_vec())
        );
        assert_eq!(
            stricter_allowed_providers(None, Some(other)),
            Some(other.to_vec())
        );
        assert_eq!(stricter_allowed_providers(None, None), None);
        // A malformed value reads as an empty list, which holds both kinds of session.
        let malformed = allowed_providers(Some(&json!({"task": {"allowedProviders": "a"}})));
        assert_eq!(malformed, Some(Vec::new()));
        assert_eq!(
            stricter_allowed_providers(Some(wide), malformed.as_deref()),
            Some(Vec::new())
        );
        assert_eq!(
            stricter_allowed_providers(None, malformed.as_deref()),
            Some(Vec::new())
        );
    }

    #[test]
    fn a_malformed_value_allows_no_provider() {
        let mut doc = json!({
            "task": {"allowedProviders": "a"},
            "[native]": {"task": {"allowedProviders": ["a", 3]}},
            "profiles": {"w": {"task": {"allowedProviders": ["ok"]}}}
        });
        let replaced = fail_closed_allowed_providers(&mut doc);
        assert_eq!(
            replaced,
            ["task.allowedProviders", "[native].task.allowedProviders"]
        );
        assert_eq!(doc["task"]["allowedProviders"], json!([]));
        assert_eq!(doc["[native]"]["task"]["allowedProviders"], json!([]));
        assert_eq!(
            doc["profiles"]["w"]["task"]["allowedProviders"],
            json!(["ok"])
        );
        assert_eq!(
            allowed_providers(Some(&json!({"task": {"allowedProviders": {"a": 1}}}))),
            Some(Vec::new())
        );
        assert_eq!(allowed_providers(Some(&json!({"task": {}}))), None);
    }
}
