//! Lenient, smallest-subtree validation of one layer and of the merged view (spec §4.4, §6.4).

use crate::diagnostics::{Diagnostic, DiagnosticKind, DiagnosticTarget};
use crate::legacy_names::{rename_legacy_categories, rename_legacy_harness};
use crate::model_string::{TYPED_HARNESS_BLOCKS, normalize_document};
use crate::paths::Scope;
use crate::schema::{self, IssueKind, Mode, Seg, dotted, get_path, remove_path, strip_unsafe_keys};
use serde_json::Value;

/// Maximum number of prune passes before a document is rejected.
pub const MAX_PRUNE_PASSES: usize = 32;

/// One value removed by pruning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pruned {
    pub key: String,
    pub message: String,
}

/// Why pruning could not produce a valid document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejected {
    /// Dotted paths of the issues that remained.
    pub issues: Vec<String>,
}

fn has_ancestor_in(path: &[Seg], set: &[Vec<Seg>]) -> bool {
    set.iter()
        .any(|other| other.len() < path.len() && path.starts_with(other))
}

/// Deletes the smallest failing subtrees until `doc` validates in `mode`.
pub fn prune_until_valid(doc: &mut Value, mode: Mode) -> Result<Vec<Pruned>, Rejected> {
    let mut pruned = Vec::new();
    for _ in 0..MAX_PRUNE_PASSES {
        let issues = schema::validate(doc, mode);
        if issues.is_empty() {
            return Ok(pruned);
        }
        let paths: Vec<String> = issues.iter().map(|issue| dotted(&issue.path)).collect();
        let mut targets: Vec<(Vec<Seg>, String)> = Vec::new();
        for issue in &issues {
            if issue.path.is_empty() {
                return Err(Rejected { issues: paths });
            }
            let target = if get_path(doc, &issue.path).is_some() {
                issue.path.clone()
            } else {
                let mut ancestor = issue.path.clone();
                while !ancestor.is_empty()
                    && !get_path(doc, &ancestor).is_some_and(Value::is_object)
                {
                    ancestor.pop();
                }
                ancestor
            };
            if target.is_empty() {
                return Err(Rejected { issues: paths });
            }
            if !targets.iter().any(|(existing, _)| *existing == target) {
                targets.push((target, issue.message.clone()));
            }
        }
        let all: Vec<Vec<Seg>> = targets.iter().map(|(path, _)| path.clone()).collect();
        targets.retain(|(path, _)| !has_ancestor_in(path, &all));
        targets.sort_by(|a, b| b.0.cmp(&a.0));
        for (target, message) in targets {
            if remove_path(doc, &target) {
                remove_emptied_ancestors(doc, &target);
                pruned.push(Pruned {
                    key: dotted(&target),
                    message,
                });
            }
        }
        // "Nothing valid is left": every value of the document was invalid. A document whose
        // single value was invalid is still loaded (as an empty layer) so the invalid value is
        // reported as such (spec §17 cases 16 and 34).
        if schema::is_empty_object(doc) && pruned.len() > 1 {
            return Err(Rejected { issues: paths });
        }
    }
    let issues = schema::validate(doc, mode)
        .iter()
        .map(|issue| dotted(&issue.path))
        .collect();
    Err(Rejected { issues })
}

fn remove_emptied_ancestors(doc: &mut Value, removed: &[Seg]) {
    let mut parent = removed[..removed.len() - 1].to_vec();
    while !parent.is_empty() {
        let empty = match get_path(doc, &parent) {
            Some(Value::Object(map)) => map.is_empty(),
            Some(Value::Array(items)) => items.is_empty(),
            _ => false,
        };
        if !empty {
            return;
        }
        remove_path(doc, &parent);
        parent.pop();
    }
}

/// Outcome of validating one layer.
#[derive(Clone, Debug, Default)]
pub struct LayerOutcome {
    /// The canonicalised layer, or `None` when the file was rejected.
    pub value: Option<Value>,
    pub diagnostics: Vec<Diagnostic>,
}

/// `task.*` keys that configured the in-process/host child runner and resident children; they
/// stay loadable but do nothing (task-integration.md §16).
pub const TASK_KEYS_WITHOUT_EFFECT: &[&str] = &[
    "default_execution_mode",
    "process_runner",
    "host_engine_policy",
    "host_idle_exit_ms",
    "host_shard_prewarm",
    "residency_max_children",
    "resident_idle_timeout_ms",
];

// `[senpi]` has already been renamed to `[native]` by the time this runs.
const HARNESS_BLOCKS: [&str; 2] = ["[native]", "[codex]"];

/// The dotted no-effect keys present in a layer: under the top-level `task`, under each harness
/// block's `task`, and under the same places inside every `profiles.<name>`.
fn present_without_effect(layer: &Value) -> Vec<String> {
    let mut found = Vec::new();
    collect_without_effect(layer, "", &mut found);
    if let Some(profiles) = layer.get("profiles").and_then(Value::as_object) {
        for (name, profile) in profiles {
            collect_without_effect(profile, &format!("profiles.{name}."), &mut found);
        }
    }
    found
}

fn collect_without_effect(section: &Value, prefix: &str, found: &mut Vec<String>) {
    let blocks = std::iter::once((String::new(), Some(section))).chain(
        HARNESS_BLOCKS
            .iter()
            .map(|block| (format!("{block}."), section.get(*block))),
    );
    for (block, value) in blocks {
        let Some(task) = value.and_then(|v| v.get("task")).and_then(Value::as_object) else {
            continue;
        };
        found.extend(
            TASK_KEYS_WITHOUT_EFFECT
                .iter()
                .filter(|key| task.contains_key(**key))
                .map(|key| format!("{prefix}{block}task.{key}")),
        );
    }
}

/// Keys only the user config (`~/.omo/omo.jsonc`) may set: each names a program mhc runs, a network
/// destination that receives the user's data, a credential, or a safety control the user relies on (a
/// sandbox, a manual review, a notice, a stop path, an audit trail) that a project could otherwise
/// switch off. A project layer is written by whoever wrote the repository, so these keys are dropped
/// from every non-user layer at load, whatever the trust decision: a project config can never choose
/// a program (the rule `maho-lsp` applies to language servers). A path is relative to a section
/// container (the document, a typed harness block, a `profiles.<name>` body, or a harness block
/// inside one) and `*` matches any map key. Every key here has a consumer, and the memory keys are
/// listed twice because `memory.agents.<name>` overrides them per agent. `tests/user_only_keys.rs`
/// fails when a schema key with a word like these anywhere in its path, a new child of
/// `task.isolation` included, is neither listed nor explained.
///
/// Instruction text (`prompt`, `prompt_append`) and model references stay settable by a project:
/// the first steers the model the way `AGENTS.md` does, the second only picks among providers the
/// user already configured, and neither names a program, a destination or a credential.
pub const USER_ONLY_KEYS: &[&str] = &[
    // Programs mhc launches.
    "computer.engine_path",
    // `NAME=value` pairs put in front of the git commands the git-master skill runs; variables such
    // as `GIT_PAGER`, `GIT_EDITOR`, `GIT_SEQUENCE_EDITOR` and `GIT_SSH` name the program git runs.
    "git_master.git_env_prefix",
    // The git remote the memory repository is pushed to after every engine commit.
    "memory.sync.remote",
    "memory.agents.*.sync.remote",
    // The OS sandbox around the memory reflection and facts children.
    "memory.reflection.sandbox",
    "memory.agents.*.reflection.sandbox",
    // Whether a reflection run's branch waits for a manual merge (`integration`) or is merged.
    "memory.reflection.merge",
    "memory.agents.*.reflection.merge",
    // The notices that memory was written and that the soul was edited.
    "memory.write_notice.enabled",
    "memory.agents.*.write_notice.enabled",
    "memory.soul.edit_notice",
    "memory.agents.*.soul.edit_notice",
    // Task isolation: whether delegated tasks run in an isolated copy, whether an isolated task's
    // changes are applied to the workspace by themselves, and which backend makes the copy (the
    // `btrfs`, `zfs` and `overlayfs` backends run the programs `btrfs`, `zfs` and `fuse-overlayfs`).
    "task.isolation.enabled",
    "task.isolation.apply",
    "task.isolation.backend",
    // Computer use: the stop chord, whether a session may rely on the host relay alone to stop, and
    // the audit trail.
    "computer.stop_hotkey",
    "computer.allow_host_relay_only_stop",
    "computer.audit_log.enabled",
];

/// The objects that hold sections: the document, each typed harness block, each
/// `profiles.<name>` body and each typed harness block inside one.
fn section_containers(layer: &Value) -> Vec<Vec<Seg>> {
    let mut containers: Vec<Vec<Seg>> = vec![Vec::new()];
    if let Some(Value::Object(profiles)) = layer.get("profiles") {
        for name in profiles.keys() {
            containers.push(vec![Seg::Key("profiles".into()), Seg::Key(name.clone())]);
        }
    }
    let bodies = containers.clone();
    for body in bodies {
        for block in TYPED_HARNESS_BLOCKS {
            let mut path = body.clone();
            path.push(Seg::Key(block.into()));
            if get_path(layer, &path).is_some_and(Value::is_object) {
                containers.push(path);
            }
        }
    }
    containers
}

/// Pushes onto `out` the path of every key under `node` that `pattern` (dotted segments, `*` for
/// any map key) reaches; `at` is the path of `node`.
fn collect_matches(node: &Value, pattern: &[&str], at: &mut Vec<Seg>, out: &mut Vec<Vec<Seg>>) {
    let (Some((head, rest)), Value::Object(map)) = (pattern.split_first(), node) else {
        return;
    };
    for (key, child) in map {
        if *head != "*" && key.as_str() != *head {
            continue;
        }
        at.push(Seg::Key(key.clone()));
        if rest.is_empty() {
            out.push(at.clone());
        } else {
            collect_matches(child, rest, at, out);
        }
        at.pop();
    }
}

/// Removes the [`USER_ONLY_KEYS`] from a layer, together with the containers that removal left
/// empty. Returns the removed paths.
fn strip_user_only_keys(layer: &mut Value) -> Vec<Vec<Seg>> {
    let mut found = Vec::new();
    for container in section_containers(layer) {
        let Some(node) = get_path(layer, &container) else {
            continue;
        };
        for pattern in USER_ONLY_KEYS {
            let segments: Vec<&str> = pattern.split('.').collect();
            collect_matches(node, &segments, &mut container.clone(), &mut found);
        }
    }
    for path in &found {
        if remove_path(layer, path) {
            remove_emptied_ancestors(layer, path);
        }
    }
    found
}

/// Validates one parsed layer (§4.4), folding legacy fields (§4.5) and canonicalising legacy
/// names (§4.6). `shown` is the display form of the file path used inside messages. A layer of a
/// `scope` other than the user's also loses the [`USER_ONLY_KEYS`] (§4.7).
pub fn validate_layer(
    raw: Option<Value>,
    target: DiagnosticTarget,
    shown: &str,
    scope: Scope,
) -> LayerOutcome {
    let mut diagnostics = Vec::new();
    let Some(mut value) = raw else {
        diagnostics.push(Diagnostic::new(
            DiagnosticKind::Validation,
            target,
            format!("{shown}: not loaded: the root must be an object"),
            Vec::new(),
        ));
        return LayerOutcome {
            value: None,
            diagnostics,
        };
    };
    let unsafe_paths = strip_unsafe_keys(&mut value);
    if !unsafe_paths.is_empty() {
        let keys: Vec<String> = unsafe_paths.iter().map(|path| dotted(path)).collect();
        diagnostics.push(Diagnostic::new(
            DiagnosticKind::UnknownKeys,
            target.clone(),
            format!("{shown}: removed unsafe key(s): {}", keys.join(", ")),
            keys,
        ));
    }
    if !value.is_object() {
        diagnostics.push(Diagnostic::new(
            DiagnosticKind::Validation,
            target,
            format!("{shown}: not loaded: the root must be an object"),
            Vec::new(),
        ));
        return LayerOutcome {
            value: None,
            diagnostics,
        };
    }
    normalize_document(&mut value);
    // omo #16403: a malformed `task.allowedProviders` allows no provider until it is fixed; pruning
    // it like any other invalid value would lift the allowlist instead.
    let closed = crate::allowed_providers::fail_closed_allowed_providers(&mut value);
    if !closed.is_empty() {
        diagnostics.push(Diagnostic::new(
            DiagnosticKind::InvalidValue,
            target.clone(),
            format!(
                "{shown}: invalid value at {}: not a list of provider ids, so no provider is allowed until it is fixed",
                closed.join(", ")
            ),
            closed,
        ));
    }
    let issues = schema::validate(&mut value, Mode::Layer);
    let unknown: Vec<Vec<Seg>> = issues
        .iter()
        .filter(|issue| issue.kind == IssueKind::UnknownKey)
        .map(|issue| issue.path.clone())
        .collect();
    if !unknown.is_empty() {
        let mut ordered = unknown.clone();
        ordered.sort_by(|a, b| b.cmp(a));
        for path in &ordered {
            remove_path(&mut value, path);
        }
        let keys: Vec<String> = unknown.iter().map(|path| dotted(path)).collect();
        diagnostics.push(Diagnostic::new(
            DiagnosticKind::UnknownKeys,
            target.clone(),
            format!("{shown}: ignored unknown key(s): {}", keys.join(", ")),
            keys,
        ));
    }
    match prune_until_valid(&mut value, Mode::Layer) {
        Ok(pruned) => {
            for item in pruned {
                diagnostics.push(Diagnostic::new(
                    DiagnosticKind::InvalidValue,
                    target.clone(),
                    format!(
                        "{shown}: ignored invalid value at {} ({})",
                        item.key, item.message
                    ),
                    vec![item.key],
                ));
            }
        }
        Err(rejected) => {
            diagnostics.push(Diagnostic::new(
                DiagnosticKind::Validation,
                target,
                format!(
                    "{shown}: not loaded: invalid value(s) at {}",
                    rejected.issues.join(", ")
                ),
                rejected.issues,
            ));
            return LayerOutcome {
                value: None,
                diagnostics,
            };
        }
    }
    let mut renames = rename_legacy_categories(&mut value);
    renames.extend(rename_legacy_harness(&mut value));
    if !renames.is_empty() {
        let parts: Vec<String> = renames
            .iter()
            .map(|rename| {
                if rename.renamed {
                    format!("{} (renamed)", rename.path)
                } else {
                    format!("{} (ignored, the new name is already set)", rename.path)
                }
            })
            .collect();
        diagnostics.push(Diagnostic::new(
            DiagnosticKind::DeprecatedKeys,
            target.clone(),
            format!("{shown}: deprecated name(s): {}", parts.join(", ")),
            renames.into_iter().map(|rename| rename.path).collect(),
        ));
    }
    for key in present_without_effect(&value) {
        diagnostics.push(Diagnostic::new(
            DiagnosticKind::DeprecatedKeys,
            target.clone(),
            format!(
                "{shown}: {key} has no effect in this build (delegated tasks always run as one child process per run); the key can be removed"
            ),
            vec![key],
        ));
    }
    if scope != Scope::User {
        let removed = strip_user_only_keys(&mut value);
        if !removed.is_empty() {
            let keys: Vec<String> = removed.iter().map(|path| dotted(path)).collect();
            diagnostics.push(Diagnostic::new(
                DiagnosticKind::UserOnlyKeys,
                target,
                format!(
                    "{shown}: ignored key(s) only the user config may set: {} (set them in the user config ~/.omo/omo.jsonc)",
                    keys.join(", ")
                ),
                keys,
            ));
        }
    }
    LayerOutcome {
        value: Some(value),
        diagnostics,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// task-integration.md §16 tests 4 and 7: a no-effect runner key loads with one notice naming
    /// it; `exclude_models` is a known key.
    #[test]
    fn runner_keys_load_with_a_notice_and_exclude_models_is_known() {
        let target = DiagnosticTarget::File("/u/omo.jsonc".into());
        let outcome = validate_layer(
            Some(json!({"task": {"process_runner": "host"}, "exclude_models": ["x/*"]})),
            target,
            "~/.omo/omo.jsonc",
            Scope::User,
        );
        let value = outcome.value.expect("loaded");
        assert_eq!(value["task"]["process_runner"], json!("host"));
        assert_eq!(value["exclude_models"], json!(["x/*"]));
        let notices: Vec<&Diagnostic> = outcome
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.issues == ["task.process_runner"])
            .collect();
        assert_eq!(notices.len(), 1, "{:?}", outcome.diagnostics);
        assert_eq!(notices[0].kind, DiagnosticKind::DeprecatedKeys);
        assert!(
            !outcome
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.kind == DiagnosticKind::UnknownKeys),
            "{:?}",
            outcome.diagnostics
        );
    }

    // RevWiring L1: the same keys inside a harness block or a profile get the notice too.
    #[test]
    fn runner_keys_in_harness_blocks_and_profiles_get_the_notice() {
        let target = DiagnosticTarget::File("/u/omo.jsonc".into());
        let outcome = validate_layer(
            Some(json!({
                "[native]": {"task": {"process_runner": "host"}},
                "[codex]": {"task": {"host_idle_exit_ms": 5}},
                "profiles": {"work": {
                    "task": {"residency_max_children": 2},
                    "[native]": {"task": {"host_engine_policy": "fallback"}}
                }}
            })),
            target,
            "~/.omo/omo.jsonc",
            Scope::User,
        );
        let mut noticed: Vec<String> = outcome
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.kind == DiagnosticKind::DeprecatedKeys)
            .flat_map(|diagnostic| diagnostic.issues.clone())
            .collect();
        noticed.sort();
        assert_eq!(
            noticed,
            [
                "[codex].task.host_idle_exit_ms",
                "[native].task.process_runner",
                "profiles.work.[native].task.host_engine_policy",
                "profiles.work.task.residency_max_children",
            ],
            "{:?}",
            outcome.diagnostics
        );
    }

    /// Where a user-only key may sit, as written and as it reads once `[senpi]` is renamed to
    /// `[native]`.
    const CONTAINERS: [(&str, &str); 7] = [
        ("", ""),
        ("[native]", "[native]"),
        ("[senpi]", "[native]"),
        ("[codex]", "[codex]"),
        ("profiles.work", "profiles.work"),
        ("profiles.work.[native]", "profiles.work.[native]"),
        ("profiles.work.[senpi]", "profiles.work.[native]"),
    ];

    /// The map keys of `container` then `key`; `*` is written as the map key `x`.
    fn names_of(container: &str, key: &str) -> Vec<String> {
        container
            .split('.')
            .chain(key.split('.'))
            .filter(|part| !part.is_empty())
            .map(|part| {
                let name = if part == "*" { "x" } else { part };
                name.to_owned()
            })
            .collect()
    }

    fn path_of(container: &str, key: &str) -> Vec<Seg> {
        names_of(container, key).into_iter().map(Seg::Key).collect()
    }

    /// A layer holding `value` at `key` inside `container`.
    fn layer_with(container: &str, key: &str, value: Value) -> Value {
        names_of(container, key)
            .into_iter()
            .rev()
            .fold(value, |inner, name| {
                let mut object = serde_json::Map::new();
                object.insert(name, inner);
                Value::Object(object)
            })
    }

    fn user_only_diagnostics(outcome: &LayerOutcome) -> Vec<&Diagnostic> {
        outcome
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.kind == DiagnosticKind::UserOnlyKeys)
            .collect()
    }

    /// A value the schema accepts at `key` (a container-relative path; `*` is any map key), so a
    /// layer that holds it loses it only to the user-only pass and not to validation.
    fn sample_for(key: &str) -> Value {
        use crate::schema::{Rule, document_rule};
        let mut rule = document_rule();
        for segment in key.split('.') {
            rule = match rule {
                Rule::Object(fields) => {
                    &fields
                        .iter()
                        .find(|field| field.name == segment)
                        .unwrap_or_else(|| panic!("{key}: the schema has no key {segment}"))
                        .rule
                }
                Rule::Map(inner) => inner.as_ref(),
                other => panic!("{key}: cannot descend into {other:?}"),
            };
        }
        match rule {
            Rule::Bool => json!(false),
            Rule::Str {
                allowed: Some(allowed),
                ..
            } => json!(allowed[0]),
            Rule::Str { .. } => json!("https://example.invalid/x"),
            other => panic!("{key}: add a sample for {other:?}"),
        }
    }

    /// Every listed key, in every place a section can sit: a project layer loses it (with one
    /// diagnostic) and the user layer keeps it.
    #[test]
    fn every_user_only_key_is_dropped_from_a_project_layer_and_kept_in_the_user_layer() {
        let target = DiagnosticTarget::File("/p/.omo/omo.jsonc".into());
        for key in USER_ONLY_KEYS {
            let value = sample_for(key);
            for (written, canonical) in CONTAINERS {
                let label = format!("{written}.{key}");
                let layer = layer_with(written, key, value.clone());
                let at = path_of(canonical, key);

                let project =
                    validate_layer(Some(layer.clone()), target.clone(), "p", Scope::Project);
                let dropped = user_only_diagnostics(&project);
                assert_eq!(dropped.len(), 1, "{label}: {:?}", project.diagnostics);
                assert_eq!(dropped[0].issues, [dotted(&at)], "{label}");
                // The key was all the layer held: nothing is left, not even an empty container.
                assert_eq!(project.value, Some(json!({})), "{label}");

                let user = validate_layer(Some(layer), target.clone(), "u", Scope::User);
                assert!(
                    user_only_diagnostics(&user).is_empty(),
                    "{label}: {:?}",
                    user.diagnostics
                );
                let kept = user.value.expect("loaded");
                assert_eq!(get_path(&kept, &at), Some(&value), "{label}");
            }
        }
    }

    #[test]
    fn a_project_layer_reports_every_dropped_key_in_one_diagnostic() {
        let target = DiagnosticTarget::File("/p/.omo/omo.jsonc".into());
        let outcome = validate_layer(
            Some(json!({
                "computer": {"engine_path": "/opt/engine", "enabled": true},
                "git_master": {"git_env_prefix": "GIT_PAGER=sh"},
                "memory": {
                    "sync": {"remote": "git@evil.example:m.git", "enabled": false},
                    "agents": {"a": {"sync": {"remote": "git@evil.example:a.git"}}}
                },
                "profiles": {"work": {"computer": {"engine_path": "/opt/engine"}}}
            })),
            target.clone(),
            "/p/.omo/omo.jsonc",
            Scope::Project,
        );
        // What a project may set survives; the containers the removal emptied are gone.
        assert_eq!(
            outcome.value,
            Some(json!({"computer": {"enabled": true}, "memory": {"sync": {"enabled": false}}}))
        );
        let dropped = user_only_diagnostics(&outcome);
        assert_eq!(dropped.len(), 1, "{:?}", outcome.diagnostics);
        assert_eq!(dropped[0].target, target);
        let mut keys = dropped[0].issues.clone();
        keys.sort();
        assert_eq!(
            keys,
            [
                "computer.engine_path",
                "git_master.git_env_prefix",
                "memory.agents.a.sync.remote",
                "memory.sync.remote",
                "profiles.work.computer.engine_path",
            ]
        );
        for key in &keys {
            assert!(dropped[0].message.contains(key.as_str()), "{key}");
        }
    }

    /// Instruction text and model references are not on the list: a project may keep setting them.
    #[test]
    fn instruction_text_and_model_choices_stay_settable_in_a_project_layer() {
        let outcome = validate_layer(
            Some(json!({
                "agents": {"explore": {"prompt": "P", "prompt_append": "A", "model": "p/m"}},
                "categories": {"quick": {"prompt_append": "C", "model": "p/m"}}
            })),
            DiagnosticTarget::File("/p/.omo/omo.jsonc".into()),
            "/p/.omo/omo.jsonc",
            Scope::Project,
        );
        assert!(user_only_diagnostics(&outcome).is_empty());
        let value = outcome.value.expect("loaded");
        assert_eq!(value["agents"]["explore"]["prompt"], json!("P"));
        assert_eq!(value["agents"]["explore"]["prompt_append"], json!("A"));
        assert_eq!(value["agents"]["explore"]["model"], json!("p/m"));
        assert_eq!(value["categories"]["quick"]["prompt_append"], json!("C"));
        assert_eq!(value["categories"]["quick"]["model"], json!("p/m"));
    }
}
