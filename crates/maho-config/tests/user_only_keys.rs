//! The tripwire behind `USER_ONLY_KEYS`: the schema may not grow a key whose name suggests a program,
//! a network destination, a credential or a sandbox until someone has decided where a project file
//! stands on it. The decision is either a line in `USER_ONLY_KEYS` or a reasoned line below.

use maho_config::schema::{Field, Rule, document_rule};
use maho_config::validate::USER_ONLY_KEYS;
use regex::Regex;
use std::collections::BTreeSet;

/// What makes a key name suspect, matched anywhere in the name and ignoring case: a path, a command,
/// a URL, a remote, a token, a secret, a key, an environment, a program, an executable or a sandbox.
const SUSPECT_NAMES: &str =
    "path|command|cmd|url|endpoint|remote|token|secret|key|env|program|executable|sandbox";

/// Suspect key names a project file may keep setting, each with the reason. A name is allowed
/// wherever it occurs, so a new key that reuses one of these names has to fit the same reason. A
/// suspect key that is not named here has to be in `USER_ONLY_KEYS`.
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
    (
        "teamAllowedPaths",
        "nothing in mhc reads it; it would widen what a team may write, so it goes into \
         USER_ONLY_KEYS before any consumer is added",
    ),
    (
        "worktreePath",
        "only its presence is read, to run that member's task isolated; the value is never a path",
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

fn name_of(path: &str) -> &str {
    path.rsplit('.').next().unwrap_or(path)
}

#[test]
fn a_key_that_names_a_program_a_destination_a_credential_or_a_sandbox_is_classified() {
    let suspect = Regex::new(&format!("(?i){SUSPECT_NAMES}")).expect("pattern");
    let unclassified: Vec<String> = key_paths()
        .into_iter()
        .filter(|path| {
            let name = name_of(path);
            suspect.is_match(name)
                && !USER_ONLY_KEYS.contains(&path.as_str())
                && !ALLOWED_NAMES.iter().any(|(allowed, _)| *allowed == name)
        })
        .collect();
    assert!(
        unclassified.is_empty(),
        "decide where a project file stands on these schema keys: add each to USER_ONLY_KEYS in \
         crates/maho-config/src/validate.rs, or its name to ALLOWED_NAMES with the reason: \
         {unclassified:?}"
    );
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
fn every_allowed_name_is_still_a_schema_key_name() {
    let paths = key_paths();
    let names: BTreeSet<&str> = paths.iter().map(|path| name_of(path)).collect();
    for (name, reason) in ALLOWED_NAMES {
        assert!(
            names.contains(name),
            "{name} ({reason}) is no longer a schema key: remove it from ALLOWED_NAMES"
        );
    }
}
