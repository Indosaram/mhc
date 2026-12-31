use regex::Regex;
use serde_json::{Map, Value};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::LazyLock,
};

static REDACTION_PATTERN: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)((?:authorization\s*[:=]\s*(?:bearer|basic)\s+)|(?:bearer\s+)|(?:[?&](?:api[_-]?key|token|secret|password|auth(?:orization)?)=))[^\s&,"'}\]]+"#,
    )
});
fn safe_text(value: &str) -> Result<String, regex::Error> {
    let pattern = REDACTION_PATTERN.as_ref().map_err(Clone::clone)?;
    // senpi `redactSecrets(text, "[redacted]")`: the session rules (environment assignments, resolved config
    // references, credential shapes) after the key regex.
    let keyed = pattern.replace_all(value, "${1}[redacted]");
    let session = crate::sensitive_output::redact_sensitive_output(
        &crate::config_reference_redaction::redact_resolved_reference_values(&keyed, "[redacted]"),
    )
    .replace("[REDACTED]", "[redacted]");
    let redacted = maho_ai::utils::secret_redaction::redact_secrets_with(&session, "[redacted]");
    if redacted.encode_utf16().count() <= 200 {
        Ok(redacted)
    } else {
        Ok(format!(
            "{}...",
            redacted.chars().take(197).collect::<String>()
        ))
    }
}
fn blocked(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "__proto__"
            | "constructor"
            | "prototype"
            | "header"
            | "headers"
            | "env"
            | "environment"
            | "authorization"
            | "credential"
            | "credentials"
            | "password"
            | "secret"
            | "token"
            | "apikey"
            | "api_key"
            | "clientsecret"
            | "client_secret"
    )
}
fn serialize_value(value: &Value) -> Result<Value, regex::Error> {
    match value {
        Value::String(value) => safe_text(value).map(Value::String),
        Value::Array(values) => values
            .iter()
            .map(serialize_value)
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(values) => values
            .iter()
            .filter(|(key, _)| !blocked(key))
            .map(|(key, value)| serialize_value(value).map(|value| (key.clone(), value)))
            .collect::<Result<Map<_, _>, _>>()
            .map(Value::Object),
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(value.clone()),
    }
}
pub fn format_line(
    timestamp: &str,
    level: &str,
    event: &str,
    data: Option<&Map<String, Value>>,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let mut entry = Map::new();
    entry.insert("ts".into(), timestamp.into());
    entry.insert("level".into(), level.into());
    entry.insert("event".into(), safe_text(event)?.into());
    for (key, value) in data.into_iter().flatten() {
        if [
            "selector",
            "candidate",
            "currentSelector",
            "originalSelector",
            "from",
            "to",
            "model",
            "provider",
            "chainKey",
            "reason",
            "skipReason",
            "classification",
            "thinkingLevel",
            "durationMs",
            "retryAfterMs",
            "error",
            "errorMessage",
            "warning",
            "trigger",
        ]
        .contains(&key.as_str())
            && !blocked(key)
        {
            entry.insert(key.clone(), serialize_value(value)?);
        }
    }
    Ok(serde_json::to_string(&entry)?)
}
pub struct FallbackLogger {
    path: PathBuf,
    max_bytes: u64,
    reported_write_failure: bool,
}
impl FallbackLogger {
    pub fn new(agent_dir: &Path, max_bytes: Option<u64>) -> Self {
        Self {
            path: agent_dir.join("logs/fallback.log"),
            max_bytes: max_bytes.filter(|v| *v > 0).unwrap_or(5 * 1024 * 1024),
            reported_write_failure: false,
        }
    }
    pub fn log(
        &mut self,
        timestamp: &str,
        level: &str,
        event: &str,
        data: Option<&Map<String, Value>>,
    ) {
        if let Err(error) = self.write(timestamp, level, event, data)
            && !self.reported_write_failure
        {
            self.reported_write_failure = true;
            crate::output_guard::maho_write_stderr(&format!(
                "Unable to write retry fallback debug log {error}\n"
            ));
        }
    }
    pub fn warn(&mut self, event: &str, data: Option<&Map<String, Value>>) {
        let ts = jiff::Timestamp::now()
            .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        self.log(&ts, "warn", event, data);
    }
    pub fn info(&mut self, event: &str, data: Option<&Map<String, Value>>) {
        let ts = jiff::Timestamp::now()
            .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        self.log(&ts, "info", event, data);
    }
    pub fn debug(&mut self, event: &str, data: Option<&Map<String, Value>>) {
        let ts = jiff::Timestamp::now()
            .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        self.log(&ts, "debug", event, data);
    }
    fn write(
        &self,
        timestamp: &str,
        level: &str,
        event: &str,
        data: Option<&Map<String, Value>>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        retire_unshared_registry_generations_once(&self.path);
        let line = format_line(timestamp, level, event, data)?;
        let redacted = crate::sensitive_output::redact_sensitive_output(
            &crate::config_reference_redaction::redact_resolved_reference_values(
                &line,
                "[redacted]",
            ),
        );
        let text = format!("{redacted}\n");
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
        match fs::metadata(&self.path) {
            Ok(meta) if meta.len() + text.len() as u64 > self.max_bytes => {
                let rotated = self.path.with_extension("log.1");
                match fs::remove_file(&rotated) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
                fs::rename(&self.path, &rotated)?;
                #[cfg(unix)]
                fs::set_permissions(rotated, fs::Permissions::from_mode(0o600))?;
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&self.path)?;
        file.write_all(text.as_bytes())?;
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
}

/// Generations written before every engine copy in a process shared one resolved-value registry
/// (omo#12965) are removed once per agent dir, guarded by `.fallback-log-v2`.
pub fn retire_unshared_registry_generations_once(file_path: &Path) {
    let Some(dir) = file_path.parent() else {
        return;
    };
    let marker = dir.join(".fallback-log-v2");
    if marker.exists() {
        return;
    }
    let _ = fs::remove_file(file_path.with_extension("log.1"));
    let _ = fs::remove_file(file_path);
    if fs::create_dir_all(dir).is_ok() {
        #[cfg(unix)]
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&marker)
        {
            let _ = file.write_all(b"");
            #[cfg(unix)]
            let _ = fs::set_permissions(&marker, fs::Permissions::from_mode(0o600));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn logs_scrub_nested_secrets_and_bearer_text() {
        let data = serde_json::json!({"headers":{"key":"secret"},"error":{"token":"hidden","detail":"Bearer test-secret"},"selector":"p/m"});
        let line = format_line("fixed", "info", "event", data.as_object()).expect("format");
        let parsed: Value = serde_json::from_str(&line).expect("parse");
        assert!(parsed.get("headers").is_none());
        assert!(parsed["error"].get("token").is_none());
        assert_eq!(parsed["selector"], "p/m");
        assert!(!line.contains("test-secret"));
    }
    /// senpi test/suite/retry-fallback-log.test.ts: `provider` is logged and credential shapes are redacted.
    #[test]
    fn logs_keep_provider_and_redact_credential_shapes() {
        let data = serde_json::json!({"provider":"openai","error":"failed with ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123"});
        let line = format_line("fixed", "info", "event", data.as_object()).expect("format");
        let parsed: Value = serde_json::from_str(&line).expect("parse");
        assert_eq!(parsed["provider"], "openai");
        assert!(
            !line.contains("ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123"),
            "{line}"
        );
    }
}
