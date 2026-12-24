//! Port of senpi `anthropic-subscription/claude-cli-environment.ts` (v2026.11.19-5).
use std::{collections::BTreeMap, path::Path};

/// Host variables that would redirect a `claude` CLI-store account away from its own dir: the secure-store redirect
/// (undocumented, moves only the keychain item), an inherited config dir, and the host's browser.
const HOST_REDIRECT_NAMES: [&str; 3] = [
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "CLAUDE_CONFIG_DIR",
    "BROWSER",
];

/// Inherited credentials the CLI reads from a file descriptor; they would beat the account's own login (senpi#4436).
const INHERITED_CREDENTIAL_DESCRIPTORS: [&str; 2] = [
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
];

/// Environment for every spawn of a CLI-store account (turns and `claude auth *`). An inherited
/// `CLAUDE_CODE_OAUTH_TOKEN` or `ANTHROPIC_API_KEY` takes precedence over the stored claude.ai login inside the CLI,
/// so they are stripped with the rest of the managed auth set before the account dir is pinned.
pub fn build_claude_cli_environment(
    parent: &BTreeMap<String, String>,
    config_dir: &Path,
    browser: Option<&str>,
) -> BTreeMap<String, String> {
    let mut environment = crate::auth_environment::strip_managed_auth_environment(parent);
    for name in HOST_REDIRECT_NAMES
        .iter()
        .chain(INHERITED_CREDENTIAL_DESCRIPTORS.iter())
    {
        environment.remove(*name);
    }
    environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        config_dir.to_string_lossy().into_owned(),
    );
    environment.insert("NO_COLOR".into(), "1".into());
    if let Some(browser) = browser {
        environment.insert("BROWSER".into(), browser.into());
    }
    environment
}

/// The inherited variables whose value is not UTF-8, for every child of this extension beside its text
/// environment, which wins. No lane may get a credential, a host redirect or Node's own switches this
/// way. A `CLAUDE_CONFIG_DIR` stays: an account with its own dir has it pinned in the text environment.
pub(crate) fn non_utf8_environment() -> Vec<(String, std::ffi::OsString)> {
    maho_support::non_utf8_env(|name| {
        name == "CLAUDE_CONFIG_DIR"
            || !(crate::auth_environment::is_managed_auth_name(name)
                || HOST_REDIRECT_NAMES.contains(&name)
                || INHERITED_CREDENTIAL_DESCRIPTORS.contains(&name)
                || matches!(name, "NODE_OPTIONS" | "DEBUG" | "DEBUG_CLAUDE_AGENT_SDK"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_the_account_dir_and_strips_every_inherited_credential_and_redirect() {
        let parent: BTreeMap<String, String> = [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN_2",
            "ANTHROPIC_API_KEY",
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_SECURESTORAGE_CONFIG_DIR",
            "BROWSER",
            "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
            "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
            "SENPI_PRIVATE",
            "PATH",
        ]
        .into_iter()
        .map(|name| (name.to_owned(), "inherited".to_owned()))
        .collect();
        let environment = build_claude_cli_environment(&parent, Path::new("/accounts/a"), None);
        assert_eq!(
            environment,
            [
                ("CLAUDE_CONFIG_DIR".to_owned(), "/accounts/a".to_owned()),
                ("NO_COLOR".to_owned(), "1".to_owned()),
                ("PATH".to_owned(), "inherited".to_owned()),
            ]
            .into()
        );
        let with_helper =
            build_claude_cli_environment(&parent, Path::new("/accounts/a"), Some("/helper"));
        assert_eq!(
            with_helper.get("BROWSER").map(String::as_str),
            Some("/helper")
        );
        assert_eq!(
            with_helper
                .into_iter()
                .filter(|(key, _)| key != "BROWSER")
                .collect::<BTreeMap<_, _>>(),
            environment
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_value_that_is_not_utf8_reaches_claude_unless_it_is_a_credential() {
        use maho_support::test_env::{has_not_utf8_variables, report_command};
        use std::os::unix::fs::PermissionsExt;
        if !has_not_utf8_variables(concat!(
            module_path!(),
            "::a_value_that_is_not_utf8_reaches_claude_unless_it_is_a_credential"
        )) {
            return;
        }
        let directory = tempfile::tempdir().expect("directory");
        let claude = directory.path().join("claude");
        let seen = directory.path().join("seen");
        let script = format!(
            "#!/bin/sh\n{{ {}; }} | tee '{}'\n",
            report_command("DATA", "ANTHROPIC_API_KEY"),
            seen.display()
        );
        std::fs::write(&claude, script).expect("script");
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700))
            .expect("permissions");
        let environment = BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);

        let run = crate::claude_cli_process::ClaudeCliRun {
            executable: &claude,
            config_dir: directory.path().to_owned(),
            parent_env: &environment,
        };
        let child = crate::claude_cli_process::spawn_claude_cli(&run, &["auth"], None)
            .expect("spawn the sign-in");
        let output = child.wait_with_output().await.expect("output");
        assert_eq!(output.stdout, b"data|none");

        std::fs::remove_file(&seen).expect("clear");
        let options = serde_json::json!({ "cwd": directory.path() });
        let query =
            crate::sdk_boundary::SdkQueryHandle::spawn(&claude, &options, &environment).await;
        assert!(query.is_err(), "the script does not speak the protocol");
        assert_eq!(std::fs::read(&seen).expect("the turn ran"), b"data|none");
    }
}
