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
