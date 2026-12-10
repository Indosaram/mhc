//! The error shape every subcommand reports: a stable code, a human message and optional details.

use serde_json::{Value, json};
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct UlwError {
    pub code: String,
    pub message: String,
    pub details: Option<Value>,
}

impl UlwError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn io(path: &Path, error: &std::io::Error) -> Self {
        Self::new(
            "ULW_LOOP_IO_ERROR",
            format!("filesystem operation on {} failed: {error}", path.display()),
        )
    }

    pub fn serialize(error: &serde_json::Error) -> Self {
        Self::new(
            "ULW_LOOP_SERIALIZE_ERROR",
            format!("could not serialize ulw-loop state: {error}"),
        )
    }

    pub fn missing(flag: &str) -> Self {
        Self::new(
            "ULW_LOOP_ARGUMENT_MISSING",
            format!("{flag} needs a non-empty value"),
        )
        .with_details(json!({ "flag": flag }))
    }

    /// The `{"ok": false, "error": {...}}` document printed in `--json` mode.
    pub fn to_json(&self) -> Value {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(details) = &self.details {
            error["details"] = details.clone();
        }
        json!({ "ok": false, "error": error })
    }
}

impl std::fmt::Display for UlwError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for UlwError {}

pub type UlwResult<T> = Result<T, UlwError>;
