//! The environment of a stdio server: secret filtering of the host session's part, then the layers.
use std::{collections::BTreeMap, ffi::OsString};

/// Variables of this process that every server outside a project policy starts with.
const AMBIENT_KEYS: [&str; 13] = [
    "HOME",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TERM",
    "USER",
    "USERPROFILE",
    "SystemRoot",
    "ComSpec",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERNAME",
];

const EXACT_KEYS: &[&str] = &[
    "NO_UPDATE_NOTIFIER",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "KUBECONFIG",
    "DATABASE_URL",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GITHUB_TOKEN",
];
const PREFIXES: &[&str] = &[
    "NPM_CONFIG_",
    "YARN_",
    "PNPM_",
    "AZURE_",
    "GCP_",
    "FIREBASE_",
    "HEROKU_",
    "VAULT_",
    "DOCKER_AUTH",
];
const SUFFIXES: &[&str] = &[
    "_KEY",
    "_SECRET",
    "_TOKEN",
    "_PASSWORD",
    "_CREDENTIAL",
    "_CREDENTIALS",
    "_API_KEY",
];

/// True when a host environment variable must not reach a stdio server (case-insensitive).
pub fn is_filtered_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    EXACT_KEYS.contains(&upper.as_str())
        || PREFIXES.iter().any(|prefix| upper.starts_with(prefix))
        || SUFFIXES.iter().any(|suffix| upper.ends_with(suffix))
}

/// Drops every filtered key from a host environment map.
pub fn filter_host_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(key, _)| !is_filtered_env_key(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// The filtered host environment with the server's configured variables on top.
pub fn server_env(
    host: Option<&BTreeMap<String, String>>,
    configured: Option<&BTreeMap<String, String>>,
    windows: bool,
) -> BTreeMap<String, String> {
    let mut env = host.map(filter_host_env).unwrap_or_default();
    overlay(&mut env, configured.cloned().unwrap_or_default(), windows);
    env
}

/// The complete environment a server is spawned with: `env` over the ambient variables, if wanted.
pub fn spawn_env(env: &BTreeMap<String, String>, ambient: bool) -> BTreeMap<String, OsString> {
    let mut merged = BTreeMap::new();
    if ambient {
        for key in AMBIENT_KEYS {
            if let Some(value) = std::env::var_os(key)
                && !value.to_string_lossy().starts_with("()")
            {
                merged.insert(key.to_owned(), value);
            }
        }
    }
    let env = env
        .iter()
        .map(|(key, value)| (key.clone(), OsString::from(value)))
        .collect();
    overlay(&mut merged, env, cfg!(windows));
    merged
}

/// Windows ignores the case of variable names: there a configured `PATH` must replace the host's
/// `Path` instead of sitting next to it. The spelling already present is kept.
fn overlay<V>(env: &mut BTreeMap<String, V>, layer: BTreeMap<String, V>, windows: bool) {
    for (key, value) in layer {
        let present = env
            .keys()
            .find(|present| windows && present.eq_ignore_ascii_case(&key))
            .cloned();
        env.insert(present.unwrap_or(key), value);
    }
}
