//! The tripwire behind `USER_ONLY_KEYS`: the schema may not grow a key with a word in its path that
//! suggests a program, a network destination, a credential or a safety control until someone has
//! decided where a project file stands on it. The decision is either a line in `USER_ONLY_KEYS` or a
//! reasoned line below.

use maho_config::schema::{Field, Rule, document_rule};
use maho_config::validate::USER_ONLY_KEYS;
use regex::Regex;
use std::collections::BTreeSet;

/// What makes a path segment suspect, matched anywhere in the segment and ignoring case: a path, a
/// command, a URL, a remote, a token, a secret, a key, an environment, a program, an executable, a
/// sandbox, isolation, an approval or a permission. Every segment of a key's path is matched, so a
/// new key below a matching container is suspect too.
const SUSPECT_WORDS: &[&str] = &[
    "path",
    "command",
    "cmd",
    "url",
    "endpoint",
    "remote",
    "token",
    "secret",
    "key",
    "env",
    "program",
    "executable",
    "sandbox",
    "isolation",
    "approv",
    "permission",
];

/// Segment names that match by accident, each with what they really are. A segment with one of
/// these names is not suspect wherever it occurs; a path whose suspect segments all have such names
/// needs no other decision.
const ALLOWED_NAMES: &[(&str, &str)] = &[
    (
        "budgetTokens",
        "a number of reasoning tokens, not a credential",
    ),
    (
        "compile_warn_tokens",
        "a number of tokens at which compiling memory warns",
    ),
    (
        "disabled_keywords",
        "ultrawork keywords to switch off, not a key",
    ),
    ("keyword_detector", "the section of those keyword lists"),
    ("maxTokens", "a cap on output tokens"),
    ("max_prompt_tokens", "a cap on prompt tokens"),
    ("max_tokens", "a cap on output tokens"),
    ("sidecar_max_tokens", "a cap on the recall sidecar's tokens"),
];

/// Suspect keys decided one by one, by full schema path: a project file may keep setting each, for
/// the reason given. A suspect path that is neither here nor covered by `USER_ONLY_KEYS` (the key
/// itself or a container above it) has to be decided before it can be added.
const ALLOWED_PATHS: &[(&str, &str)] = &[
    (
        "agents.*.permission",
        "nothing in mhc reads it; a permission a project could widen goes into USER_ONLY_KEYS \
         before any consumer is added",
    ),
    (
        "task.isolation.commits",
        "nothing in mhc reads it; decide again when a consumer is added",
    ),
    (
        "task.isolation.merge",
        "how an isolated task's changes come back, as a patch or as a branch picked onto HEAD; \
         whether they come back at all stays with task.isolation.apply, which is user-only",
    ),
    (
        "teams.*.members.[].worktreePath",
        "only its presence is read, to run that member's task isolated; the value is never a path",
    ),
    (
        "teams.*.sessionPermission",
        "nothing in mhc reads it; it goes into USER_ONLY_KEYS before any consumer is added",
    ),
    (
        "teams.*.teamAllowedPaths",
        "nothing in mhc reads it; it would widen what a team may write, so it goes into \
         USER_ONLY_KEYS before any consumer is added",
    ),
];

/// Every key of the schema as a path relative to the object that holds sections, so a harness block
/// or a profile body reads like the document itself: `[native].computer.engine_path` is
/// `computer.engine_path`. A map's keys read `*` and a list's elements `[]`.
fn key_paths() -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    walk(document_rule(), &mut Vec::new(), &mut paths);
    paths
}

fn walk(rule: &Rule, at: &mut Vec<String>, out: &mut BTreeSet<String>) {
    match rule {
        Rule::Object(fields) => {
            for field in fields {
                if holds_sections(field) {
                    let inner = match &field.rule {
                        Rule::Map(inner) => inner.as_ref(),
                        other => other,
                    };
                    walk(inner, &mut Vec::new(), out);
                    continue;
                }
                at.push(field.name.to_owned());
                out.insert(at.join("."));
                walk(&field.rule, at, out);
                at.pop();
            }
        }
        Rule::Map(inner) => {
            at.push("*".to_owned());
            walk(inner, at, out);
            at.pop();
        }
        Rule::Array(inner) => {
            at.push("[]".to_owned());
            walk(inner, at, out);
            at.pop();
        }
        Rule::ByType(alternatives) => {
            for alternative in alternatives {
                walk(alternative, at, out);
            }
        }
        Rule::Tagged { variants, .. } => {
            for (_, variant) in variants {
                walk(variant, at, out);
            }
        }
        _ => {}
    }
}

fn holds_sections(field: &Field) -> bool {
    field.name == "profiles" || field.name.starts_with('[')
}

fn suspect() -> Regex {
    Regex::new(&format!("(?i){}", SUSPECT_WORDS.join("|"))).expect("pattern")
}

/// The named segments of a path: its map keys (`*`) and list elements (`[]`) are left out.
fn segments(path: &str) -> impl Iterator<Item = &str> {
    path.split('.')
        .filter(|segment| *segment != "*" && *segment != "[]")
}

/// Whether no other key of `paths` sits below `path`.
fn is_leaf(path: &str, paths: &BTreeSet<String>) -> bool {
    let prefix = format!("{path}.");
    !paths.iter().any(|other| other.starts_with(&prefix))
}

/// Whether `path` is a `USER_ONLY_KEYS` entry or sits below one.
fn covered_by_user_only(path: &str) -> bool {
    USER_ONLY_KEYS
        .iter()
        .any(|key| path == *key || path.starts_with(&format!("{key}.")))
}

/// The leaves of `paths` with a suspect segment that nothing has decided yet. Only leaves need a
/// decision, one by one, so a new child of a matching container cannot slip through.
fn unclassified(paths: &BTreeSet<String>) -> Vec<String> {
    let suspect = suspect();
    paths
        .iter()
        .filter(|path| is_leaf(path, paths))
        .filter(|path| {
            let flagged: Vec<&str> = segments(path)
                .filter(|segment| suspect.is_match(segment))
                .collect();
            !flagged.is_empty()
                && !covered_by_user_only(path)
                && !ALLOWED_PATHS
                    .iter()
                    .any(|(allowed, _)| *allowed == path.as_str())
                && !flagged
                    .iter()
                    .all(|segment| ALLOWED_NAMES.iter().any(|(name, _)| name == segment))
        })
        .cloned()
        .collect()
}

#[test]
fn a_key_with_a_suspect_word_anywhere_in_its_path_is_classified() {
    let missing = unclassified(&key_paths());
    assert!(
        missing.is_empty(),
        "decide where a project file stands on these schema keys: add each to USER_ONLY_KEYS in \
         crates/maho-config/src/validate.rs, or its path to ALLOWED_PATHS (a name that matches by \
         accident goes to ALLOWED_NAMES) with the reason: {missing:?}"
    );
}

#[test]
fn a_new_child_of_a_flagged_container_is_flagged() {
    let paths: BTreeSet<String> = [
        "task.isolation",
        "task.isolation.enabled",
        "task.isolation.newly_added",
        "keyword_detector",
        "keyword_detector.newly_added",
        "plain",
        "plain.newly_added",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(unclassified(&paths), ["task.isolation.newly_added"]);
}

#[test]
fn every_user_only_key_is_a_schema_key() {
    let paths = key_paths();
    for key in USER_ONLY_KEYS {
        assert!(paths.contains(*key), "{key} is not a key of the schema");
    }
}

#[test]
fn no_user_only_key_is_listed_twice() {
    let unique: BTreeSet<&&str> = USER_ONLY_KEYS.iter().collect();
    assert_eq!(unique.len(), USER_ONLY_KEYS.len());
}

#[test]
fn every_allowed_name_is_still_a_suspect_segment_of_the_schema() {
    let suspect = suspect();
    let paths = key_paths();
    let flagged: BTreeSet<&str> = paths
        .iter()
        .flat_map(|path| segments(path))
        .filter(|segment| suspect.is_match(segment))
        .collect();
    for (name, reason) in ALLOWED_NAMES {
        assert!(
            flagged.contains(name),
            "{name} ({reason}) is not a suspect segment of any schema key: remove it from \
             ALLOWED_NAMES"
        );
    }
}

#[test]
fn every_allowed_path_is_a_suspect_schema_leaf_that_is_not_user_only() {
    let suspect = suspect();
    let paths = key_paths();
    for (path, reason) in ALLOWED_PATHS {
        assert!(
            paths.contains(*path),
            "{path} ({reason}) is not a key of the schema"
        );
        assert!(
            is_leaf(path, &paths),
            "{path} has keys below it: allow them one by one"
        );
        assert!(
            segments(path).any(|segment| suspect.is_match(segment)),
            "{path} ({reason}) has no suspect segment: remove it from ALLOWED_PATHS"
        );
        assert!(
            !covered_by_user_only(path),
            "{path} is user-only and allowed at once"
        );
    }
}
