use crate::{
    external_pattern::{ExternalPathMatcher, create_external_path_matcher, matches_path_text},
    types::{Action, Rule},
    wildcard,
};

/// The permissions whose targets are paths.
pub(crate) const PATH_PERMISSIONS: [&str; 6] = [
    "read",
    "edit",
    "list",
    "grep",
    "external_directory",
    "credential_file",
];

/// Last match wins over every ruleset; `external_directory` rules also match by filesystem
/// identity (senpi#4351) through [`create_external_path_matcher`].
pub fn evaluate(permission: &str, pattern: &str, rulesets: &[&[Rule]]) -> Rule {
    evaluate_patterns(permission, &[pattern], rulesets)
}

/// [`evaluate`] for a target with several spellings: a rule matching any of them matches.
pub fn evaluate_patterns(permission: &str, patterns: &[&str], rulesets: &[&[Rule]]) -> Rule {
    let matcher =
        (permission == "external_directory").then(|| create_external_path_matcher(false, None));
    evaluate_with(permission, patterns, rulesets, matcher.as_ref(), None)
}

/// [`evaluate_patterns`] for a call whose opened file is known: `covers` tells whether a rule governs that file.
pub fn evaluate_opened(
    permission: &str,
    patterns: &[&str],
    ruleset: &[Rule],
    covers: &dyn Fn(&Rule) -> bool,
) -> Rule {
    evaluate_with(permission, patterns, &[ruleset], None, Some(covers))
}

/// Evaluate a lexical spelling without letting a resolved rule erase its ancestry.
pub fn evaluate_external_spelling(
    patterns: &[&str],
    ruleset: &[Rule],
    canonical_case: Option<&dyn Fn(&str) -> String>,
) -> Rule {
    let matcher = create_external_path_matcher(true, canonical_case);
    evaluate_with(
        "external_directory",
        patterns,
        &[ruleset],
        Some(&matcher),
        None,
    )
}

fn evaluate_with(
    permission: &str,
    patterns: &[&str],
    rulesets: &[&[Rule]],
    external: Option<&ExternalPathMatcher<'_>>,
    covers: Option<&dyn Fn(&Rule) -> bool>,
) -> Rule {
    let windows_path = cfg!(windows) && PATH_PERMISSIONS.contains(&permission);
    rulesets
        .iter()
        .rev()
        .flat_map(|rules| rules.iter().rev())
        .find(|rule| {
            wildcard::matches(permission, &rule.permission)
                && (patterns.iter().any(|pattern| {
                    let text = matches_pattern(pattern, &rule.pattern, windows_path)
                        && !(covers.is_some() && allows_by_parent_spelling(rule, pattern));
                    text || external
                        .is_some_and(|external| external.matches(pattern, &rule.pattern))
                }) || covers.is_some_and(|covers| covers(rule)))
        })
        .cloned()
        .unwrap_or_else(|| Rule {
            action: Action::Ask,
            permission: permission.into(),
            pattern: "*".into(),
        })
}

/// `docs/../secret/x` reads like `docs/*` but opens `secret/x`: where the opened file is known, only that file can
/// earn such a spelling an allow.
fn allows_by_parent_spelling(rule: &Rule, value: &str) -> bool {
    rule.action == Action::Allow
        && rule.pattern != "*"
        && value.split(['/', '\\']).any(|part| part == "..")
}

fn matches_pattern(value: &str, pattern: &str, windows_path: bool) -> bool {
    matches_path_text(value, pattern, windows_path)
        || pattern
            .strip_suffix(" *")
            .is_some_and(|prefix| matches_path_text(value, prefix, windows_path))
}
