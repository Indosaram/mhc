//! Argument conventions shared by every subcommand: boolean flags, `--flag value` /
//! `--flag=value` value flags, and JSON-or-path values.

use serde_json::Value;
use std::path::Path;

/// Flags that take a value; their space-form value is not a positional word.
const VALUE_FLAGS: &[&str] = &[
    "session-id",
    "brief",
    "brief-file",
    "codex-goal-mode",
    "validation-batch-json",
    "goal-id",
    "goal",
    "criterion-id",
    "status",
    "evidence",
    "notes",
    "title",
    "objective",
    "codex-goal-json",
    "quality-gate-json",
    "kind",
    "source",
    "rationale",
    "idempotency-key",
    "children",
    "order",
    "replacements",
    "scenario",
    "expected-evidence",
    "user-model",
    "proposals-json",
    "blocked-reason",
];

#[derive(Debug, Clone, Default)]
pub struct Args {
    tokens: Vec<String>,
}

impl Args {
    pub fn new(tokens: &[String]) -> Self {
        Self {
            tokens: tokens.to_vec(),
        }
    }

    /// True when a boolean flag such as `--json` appears anywhere.
    pub fn flag(&self, name: &str) -> bool {
        let long = format!("--{name}");
        self.tokens.iter().any(|token| *token == long)
    }

    /// True when the value flag appears in either form, even without a usable value.
    pub fn has_flag_form(&self, name: &str) -> bool {
        let long = format!("--{name}");
        let prefix = format!("--{name}=");
        self.tokens
            .iter()
            .any(|token| *token == long || token.starts_with(&prefix))
    }

    /// The raw (untrimmed) value of a value flag. In the space form a next token starting with
    /// `--` is not taken, and the flag then counts as absent.
    pub fn value(&self, name: &str) -> Option<String> {
        let long = format!("--{name}");
        let prefix = format!("--{name}=");
        let mut index = 0;
        while index < self.tokens.len() {
            let token = &self.tokens[index];
            if let Some(value) = token.strip_prefix(&prefix) {
                return Some(value.to_owned());
            }
            if *token == long {
                return self
                    .tokens
                    .get(index + 1)
                    .filter(|next| !next.starts_with("--"))
                    .cloned();
            }
            index += 1;
        }
        None
    }

    /// The trimmed value of a value flag; blank counts as missing.
    pub fn required(&self, name: &str) -> Option<String> {
        self.value(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    /// Words that are neither flags nor the space-form value of a value flag.
    pub fn positionals(&self) -> Vec<String> {
        let mut words = Vec::new();
        let mut index = 0;
        while index < self.tokens.len() {
            let token = &self.tokens[index];
            if let Some(name) = token.strip_prefix("--") {
                let takes_value = !name.contains('=') && VALUE_FLAGS.contains(&name);
                let next_is_value = self
                    .tokens
                    .get(index + 1)
                    .is_some_and(|next| !next.starts_with("--"));
                index += if takes_value && next_is_value { 2 } else { 1 };
                continue;
            }
            words.push(token.clone());
            index += 1;
        }
        words
    }
}

/// Why a JSON-or-path value could not be used.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonInputError {
    /// Inline text that is not JSON.
    InlineInvalid(String),
    /// A path that cannot be read.
    Unreadable(String),
    /// A readable file whose content is not JSON.
    FileInvalid(String),
}

impl JsonInputError {
    pub fn describe(&self, flag: &str) -> String {
        match self {
            Self::InlineInvalid(reason) => format!("{flag} is not valid inline JSON: {reason}"),
            Self::Unreadable(reason) => {
                format!("{flag} is neither inline JSON nor a readable file: {reason}")
            }
            Self::FileInvalid(reason) => format!("{flag} names a file that is not JSON: {reason}"),
        }
    }
}

/// Inline JSON when the trimmed text starts with `{` or `[`; otherwise a cwd-relative path whose
/// content must be JSON.
pub fn json_or_path(value: &str, repo_root: &Path) -> Result<Value, JsonInputError> {
    let trimmed = value.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return serde_json::from_str(trimmed)
            .map_err(|error| JsonInputError::InlineInvalid(error.to_string()));
    }
    let path = repo_root.join(trimmed);
    let text = std::fs::read_to_string(&path)
        .map_err(|error| JsonInputError::Unreadable(format!("{}: {error}", path.display())))?;
    serde_json::from_str(&text)
        .map_err(|error| JsonInputError::FileInvalid(format!("{}: {error}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(tokens: &[&str]) -> Args {
        let owned: Vec<String> = tokens.iter().map(|token| (*token).to_owned()).collect();
        Args::new(&owned)
    }

    #[test]
    fn a_value_flag_reads_both_forms_and_trims_when_required() {
        // Given the space form, the equals form and a blank value.
        let spaced = args(&["--brief", " text ", "--json"]);
        let joined = args(&["--brief=text"]);
        let blank = args(&["--brief", "  "]);
        // When the values are read.
        // Then both forms give the value, and a blank one counts as missing when required.
        assert_eq!(spaced.value("brief").as_deref(), Some(" text "));
        assert_eq!(spaced.required("brief").as_deref(), Some("text"));
        assert!(spaced.flag("json"));
        assert_eq!(joined.required("brief").as_deref(), Some("text"));
        assert_eq!(blank.required("brief"), None);
    }

    #[test]
    fn a_next_token_that_looks_like_a_flag_is_not_taken_as_the_value() {
        // Given a value flag followed by another flag.
        let tokens = args(&["--brief", "--json"]);
        // When the value is read.
        // Then the flag is absent, although its form is present, and the equals form still works.
        assert_eq!(tokens.value("brief"), None);
        assert!(tokens.has_flag_form("brief"));
        assert_eq!(
            args(&["--brief=--odd"]).value("brief").as_deref(),
            Some("--odd")
        );
    }

    #[test]
    fn positionals_skip_flags_and_the_values_of_value_flags() {
        // Given words mixed with flags.
        let tokens = args(&[
            "make",
            "it",
            "--session-id",
            "x",
            "fast",
            "--json",
            "--brief=y",
        ]);
        // When the positional words are collected.
        // Then only the plain words remain, in order.
        assert_eq!(tokens.positionals(), ["make", "it", "fast"]);
    }

    #[test]
    fn json_or_path_reads_inline_json_or_a_file_and_names_what_failed() {
        // Given a directory with one good and one broken JSON file.
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("good.json"), "{\"a\": 1}").expect("write");
        std::fs::write(dir.path().join("bad.json"), "not json").expect("write");
        // When values are read inline, from files and from a missing path.
        let inline = json_or_path(" [1, 2] ", dir.path());
        let good = json_or_path("good.json", dir.path());
        let broken_inline = json_or_path("{oops", dir.path());
        let broken_file = json_or_path("bad.json", dir.path());
        let missing = json_or_path("absent.json", dir.path());
        // Then each case yields its own outcome.
        assert_eq!(inline.expect("inline"), serde_json::json!([1, 2]));
        assert_eq!(good.expect("file"), serde_json::json!({"a": 1}));
        assert!(matches!(
            broken_inline,
            Err(JsonInputError::InlineInvalid(_))
        ));
        assert!(matches!(broken_file, Err(JsonInputError::FileInvalid(_))));
        assert!(matches!(missing, Err(JsonInputError::Unreadable(_))));
    }
}
