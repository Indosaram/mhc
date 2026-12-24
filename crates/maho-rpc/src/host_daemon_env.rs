use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::LazyLock;

/// The exact names the provider lookup and the numbered slots read, so that a daemon and a direct process
/// see the same credentials (senpi#3531).
static PROVIDER_CREDENTIAL_ENV_NAMES: LazyLock<HashSet<String>> = LazyLock::new(|| {
    maho_ai::env_api_keys::provider_credential_env_names()
        .into_iter()
        .map(str::to_owned)
        .chain(maho_core::credential_pool::env_slots::env_slot_var_names())
        .collect()
});

const TRANSIENT_DAEMON_ENV_NAMES: &[&str] = &[
    "PI_SESSION_ID",
    "PI_SESSION_FILE",
    "PI_SESSION_CWD",
    "PI_GOAL_STORE_FILE",
    "PI_PROVIDER",
    "PI_MODEL",
    "PI_REASONING_LEVEL",
    "OMO_BROWSER_ENGINE",
    "PI_PROMPT_CACHE_SAFE_WAIT_SECONDS",
    "SENPI_PY_KERNEL_PARENT_PID",
    "SENPI_RPC_HOST_WATCH_FD",
    "SENPI_RPC_HOST_WATCH_PPID",
    "SENPI_RPC_HOST_WATCH_PSTART",
    "SENPI_RPC_HOST_WATCH_PSTART_TICKS",
    "SENPI_RPC_HOST_LIFETIME_FIFO",
    "SENPI_RPC_HOST_SCRATCH_DIR",
    "SENPI_RPC_HOST_CLEANUP_PATHS",
    "SENPI_RPC_HOST_PUBLIC_SOCKET",
    "SENPI_RPC_HOST_INSTANCE_ID",
    "SENPI_RPC_HOST_GENERATION",
    "SENPI_RPC_HOST_DAEMON_DIR",
    "SENPI_RPC_HOST_EXPECTED_RUNTIME_BUILD_ID",
    "SENPI_RPC_HOST_STARTUP_EVENTS",
    "SENPI_RPC_SOCKET_SECRET_FILE",
    "SENPI_RPC_ORIGIN_HOST_INSTANCE",
    "SENPI_RPC_CLIENT_CAPABILITIES",
    "SENPI_ENGINE_TRUST",
    "SENPI_ENGINE_TRUST_HOP",
];

/// A name one session or one host generation owns; a caller may never pass it to a child either (senpi#4381).
pub fn is_transient_daemon_env_name(name: &str) -> bool {
    TRANSIENT_DAEMON_ENV_NAMES.contains(&name)
        || name
            .strip_prefix("MAHO_")
            .or_else(|| name.strip_prefix("SENPI_"))
            .is_some_and(|suffix| {
                suffix.starts_with("RPC_INTERNAL_KEY")
                    || TRANSIENT_DAEMON_ENV_NAMES.iter().any(|transient| {
                        transient
                            .split_once('_')
                            .is_some_and(|(_, rest)| rest == suffix)
                    })
            })
}

pub fn daemon_env_is_allowed(name: &str, platform: &str) -> bool {
    let upper;
    let name = if platform == "win32" {
        upper = name.to_uppercase();
        upper.as_str()
    } else {
        name
    };
    // mhc reads every setting under its own `MAHO_` brand prefix as well (`maho_core::brand::env_value`), so the
    // `MAHO_` alias of a transient name identifies the same session or host and is dropped with it.
    if is_transient_daemon_env_name(name) {
        return false;
    }
    if platform == "win32"
        && [
            "SYSTEMROOT",
            "SYSTEMDRIVE",
            "WINDIR",
            "COMSPEC",
            "PATHEXT",
            "TEMP",
            "TMP",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "PROGRAMFILES",
            "PROGRAMFILES(X86)",
            "PROGRAMDATA",
            "HOMEDRIVE",
            "HOMEPATH",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
            "OS",
        ]
        .contains(&name)
    {
        return true;
    }
    [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "TERM",
        "LANG",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        // senpi lists the three names above only. `ALL_PROXY` is where a SOCKS proxy is set, and curl reads
        // `http_proxy` in lower case only.
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
        "all_proxy",
        // The certificates that TLS clients trust.
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "NODE_EXTRA_CA_CERTS",
        "BSK_HOME",
        "BSK_BIN",
    ]
    .contains(&name)
        || PROVIDER_CREDENTIAL_ENV_NAMES.contains(name)
        || [
            "LC_",
            "XDG_",
            // The brand's own lane (senpi `^(SENPI|OMO|PI)_`): mhc's brand prefix is `MAHO_`
            // (`maho_core::brand::LEGACY_ENV_PREFIXES`), so its settings reach the daemon too.
            "MAHO_",
            "SENPI_",
            "OMO_",
            "PI_",
            "ANTHROPIC_",
            "OPENAI_",
            "GOOGLE_",
            "GEMINI_",
            "AZURE_",
            "AWS_",
            "OPENROUTER_",
            "XAI_",
            "MISTRAL_",
            "DEEPSEEK_",
            "GROQ_",
            "CEREBRAS_",
            "MINIMAX_",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || name.strip_suffix("_API_KEY").is_some_and(|prefix| {
            !prefix.is_empty()
                && prefix
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        })
}
pub fn daemon_env_overrides(
    process_env: &BTreeMap<String, Option<String>>,
    spec_env: &BTreeMap<String, String>,
    platform: &str,
) -> BTreeMap<String, Option<String>> {
    let mut overrides = process_env
        .keys()
        .filter(|name| !daemon_env_is_allowed(name, platform))
        .map(|name| (name.clone(), None))
        .collect::<BTreeMap<_, _>>();
    overrides.extend(
        spec_env
            .iter()
            .filter(|(name, _)| daemon_env_is_allowed(name, platform))
            .map(|(name, value)| (name.clone(), Some(value.clone()))),
    );
    overrides
}
pub fn daemon_env_keys(
    process_env: &BTreeMap<String, Option<String>>,
    spec_env: &BTreeMap<String, String>,
    platform: &str,
) -> Vec<String> {
    // On Windows `https_proxy` and `HTTPS_PROXY` are one variable.
    let mut seen = HashSet::new();
    process_env
        .keys()
        .filter(|name| daemon_env_is_allowed(name, platform))
        .chain(
            spec_env
                .keys()
                .filter(|name| daemon_env_is_allowed(name, platform)),
        )
        .filter(|name| platform != "win32" || seen.insert(name.to_uppercase()))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}
pub fn write_daemon_env_keys(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
    keys: &[String],
) -> Result<(), crate::host_daemon_paths::HostDaemonStateError> {
    crate::host_daemon_state::write_state_file(
        &paths.dir.join("env-keys.json"),
        &serde_json::json!({"env_keys":keys}),
    )
}
pub fn read_daemon_env_keys(
    paths: &crate::host_daemon_paths::HostDaemonPaths,
) -> std::io::Result<Vec<String>> {
    let text = crate::host_daemon_state::read_file_or_undefined(&paths.dir.join("env-keys.json"))?;
    let parsed = crate::host_daemon_state::parse_json(text.as_deref());
    Ok(parsed
        .as_ref()
        .and_then(|record| record.get("env_keys"))
        .and_then(serde_json::Value::as_array)
        .map(|keys| {
            keys.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn persisted_keys_ignore_non_strings() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("socket", temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        assert!(read_daemon_env_keys(&paths).unwrap().is_empty());
        write_daemon_env_keys(&paths, &["PATH".into()]).unwrap();
        assert_eq!(read_daemon_env_keys(&paths).unwrap(), vec!["PATH"]);
        crate::host_daemon_state::write_state_file(
            &paths.dir.join("env-keys.json"),
            &serde_json::json!({"env_keys":[false,"HOME",1]}),
        )
        .unwrap();
        assert_eq!(read_daemon_env_keys(&paths).unwrap(), vec!["HOME"]);
    }
    #[test]
    fn posix_is_case_sensitive_and_windows_keeps_wiring() {
        assert!(!daemon_env_is_allowed("Path", "linux"));
        assert!(daemon_env_is_allowed("Path", "win32"));
        assert!(daemon_env_is_allowed("SystemRoot", "win32"));
        assert!(!daemon_env_is_allowed("SystemRoot", "linux"));
    }
    #[test]
    fn proxy_and_certificate_settings_pass_in_every_spelling() {
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "ALL_PROXY"] {
            for platform in ["linux", "darwin", "win32"] {
                assert!(daemon_env_is_allowed(name, platform), "{name} {platform}");
                assert!(
                    daemon_env_is_allowed(&name.to_lowercase(), platform),
                    "{name} in lower case, {platform}"
                );
            }
        }
        for name in ["SSL_CERT_FILE", "SSL_CERT_DIR", "NODE_EXTRA_CA_CERTS"] {
            assert!(daemon_env_is_allowed(name, "linux"), "{name}");
        }
        assert!(!daemon_env_is_allowed("ftp_proxy", "linux"));
    }
    #[test]
    fn one_windows_variable_is_named_once() {
        let process = BTreeMap::from([("HTTPS_PROXY".into(), Some("a".into()))]);
        let spec = BTreeMap::from([("https_proxy".into(), "b".into())]);
        assert_eq!(
            daemon_env_keys(&process, &spec, "win32"),
            vec!["HTTPS_PROXY"]
        );
        assert_eq!(
            daemon_env_keys(&process, &spec, "linux"),
            vec!["HTTPS_PROXY", "https_proxy"]
        );
    }
    #[test]
    fn every_provider_credential_name_passes() {
        for provider in maho_ai::env_api_keys::api_key_env_providers() {
            for name in maho_ai::env_api_keys::get_api_key_env_vars(provider)
                .into_iter()
                .flatten()
            {
                assert!(daemon_env_is_allowed(name, "linux"), "{provider}: {name}");
                assert!(daemon_env_is_allowed(name, "win32"), "{provider}: {name}");
            }
        }
        for name in [
            "HF_TOKEN",
            "HF_TOKEN_2",
            "COPILOT_GITHUB_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN_2",
            "GROQ_API_KEY_16",
            "TOGETHER_API_KEY_2",
            "GCLOUD_PROJECT",
        ] {
            assert!(daemon_env_is_allowed(name, "linux"), "{name}");
        }
        for name in ["GH_TOKEN", "HF_TOKEN_17", "CLAUDE_CODE_OAUTH_TOKEN_FILE"] {
            assert!(!daemon_env_is_allowed(name, "linux"), "{name}");
        }
    }
    #[test]
    fn exact_provider_and_credential_patterns() {
        for name in [
            "SENPI_RPC_HOST",
            "OMO_X",
            "PI_X",
            "AWS_REGION",
            "CUSTOM_API_KEY",
            "LC_ALL",
            "XDG_DATA_HOME",
        ] {
            assert!(daemon_env_is_allowed(name, "linux"), "{name}");
        }
        for name in [
            "CI_TOKEN",
            "DATABASE_URL",
            "_API_KEY",
            "lower_API_KEY",
            "MOM_X",
            "OPENAIKEY",
        ] {
            assert!(!daemon_env_is_allowed(name, "linux"), "{name}");
        }
    }
    /// mhc's brand lane is `MAHO_`: a setting such as `MAHO_CLAUDE_ACCOUNT_ROOT` reaches the daemon, while the
    /// `MAHO_` alias of a transient session or host variable is still dropped.
    #[test]
    fn the_maho_brand_lane_reaches_the_daemon_without_its_transient_aliases() {
        for name in ["MAHO_CLAUDE_ACCOUNT_ROOT", "MAHO_CODING_AGENT_DIR"] {
            assert!(daemon_env_is_allowed(name, "linux"), "{name}");
        }
        for name in [
            "MAHO_SESSION_ID",
            "MAHO_RPC_HOST_WATCH_FD",
            "MAHO_RPC_HOST_INSTANCE_ID",
            "MAHO_BROWSER_ENGINE",
        ] {
            assert!(!daemon_env_is_allowed(name, "linux"), "{name}");
        }
    }
    #[test]
    fn transient_session_and_host_variables_override_allowed_prefixes() {
        for name in [
            "PI_SESSION_ID",
            "PI_SESSION_FILE",
            "PI_SESSION_CWD",
            "PI_PROVIDER",
            "PI_MODEL",
            "OMO_BROWSER_ENGINE",
            "SENPI_RPC_HOST_WATCH_FD",
            "SENPI_RPC_HOST_DAEMON_DIR",
        ] {
            assert!(!daemon_env_is_allowed(name, "linux"), "{name}");
            assert!(
                !daemon_env_is_allowed(&name.to_ascii_lowercase(), "win32"),
                "{name} on Windows"
            );
        }
    }
    #[test]
    fn explicit_spec_wins_and_unknown_values_are_dropped() {
        let process = BTreeMap::from([
            ("PATH".into(), Some("path".into())),
            ("CI_TOKEN".into(), Some("value".into())),
            ("DATABASE_URL".into(), None),
        ]);
        let spec = BTreeMap::from([
            ("SENPI_OFFLINE".into(), "1".into()),
            ("CI_TOKEN".into(), "explicit".into()),
            ("SENPI_RPC_INTERNAL_KEY_STDIN".into(), "1".into()),
        ]);
        assert_eq!(
            daemon_env_overrides(&process, &spec, "linux"),
            BTreeMap::from([
                ("CI_TOKEN".into(), None),
                ("DATABASE_URL".into(), None),
                ("SENPI_OFFLINE".into(), Some("1".into())),
            ])
        );
        assert_eq!(
            daemon_env_keys(&process, &spec, "linux"),
            vec!["PATH", "SENPI_OFFLINE"]
        );
    }
    #[test]
    fn browser_skill_install_vars_pass_through_without_unrelated_bsk_vars() {
        assert!(daemon_env_is_allowed("BSK_HOME", "linux"));
        assert!(daemon_env_is_allowed("BSK_BIN", "linux"));
        assert!(!daemon_env_is_allowed("BSK_TOKEN", "linux"));
        assert!(!daemon_env_is_allowed(
            "SENPI_RPC_SOCKET_SECRET_FILE",
            "linux"
        ));
        assert!(!daemon_env_is_allowed("MAHO_RPC_INTERNAL_KEY_FD", "linux"));
    }
}
