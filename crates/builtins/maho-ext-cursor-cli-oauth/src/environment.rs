use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub const CURSOR_AGENT_ENVIRONMENT_PASSTHROUGH: [&str; 5] =
    ["PATH", "TERM", "LANG", "LC_ALL", "FORCE_COLOR"];

/// What node.exe and the tools it starts need from Windows itself.
const WINDOWS_ENVIRONMENT_PASSTHROUGH: [&str; 8] = [
    "SystemRoot",
    "windir",
    "SystemDrive",
    "ComSpec",
    "PATHEXT",
    "TEMP",
    "TMP",
    "PROCESSOR_ARCHITECTURE",
];

/// A variable of `environment`; Windows spells names in any case (`Path`), so it ignores case there.
pub(crate) fn lookup<'a>(
    environment: &'a BTreeMap<String, String>,
    name: &str,
    windows: bool,
) -> Option<&'a str> {
    if let Some(value) = environment.get(name) {
        return Some(value);
    }
    if !windows {
        return None;
    }
    environment
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// The default `%APPDATA%` of a user profile.
pub(crate) fn roaming_app_data(home: &Path) -> PathBuf {
    home.join("AppData").join("Roaming")
}

/// The inherited variables whose value is not UTF-8, by the same allowlist; [`cursor_agent_environment`]
/// cannot hold them and wins over them.
pub(crate) fn non_utf8_environment() -> Vec<(String, std::ffi::OsString)> {
    maho_support::non_utf8_env(|name| {
        CURSOR_AGENT_ENVIRONMENT_PASSTHROUGH.contains(&name)
            || cfg!(windows)
                && CURSOR_AGENT_ENVIRONMENT_PASSTHROUGH
                    .iter()
                    .chain(&WINDOWS_ENVIRONMENT_PASSTHROUGH)
                    .any(|allowed| name.eq_ignore_ascii_case(allowed))
    })
}

/// Build the complete child environment; never inherit authentication or remote-session markers.
pub fn cursor_agent_environment(
    home: &str,
    source: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    environment_for(home, source, cfg!(windows))
}

fn environment_for(
    home: &str,
    source: &BTreeMap<String, String>,
    windows: bool,
) -> BTreeMap<String, String> {
    let mut environment = BTreeMap::from([
        ("HOME".into(), home.into()),
        ("AGENT_CLI_CREDENTIAL_STORE".into(), "file".into()),
    ]);
    let mut passthrough = CURSOR_AGENT_ENVIRONMENT_PASSTHROUGH.to_vec();
    if windows {
        passthrough.extend(WINDOWS_ENVIRONMENT_PASSTHROUGH);
        let profile = Path::new(home);
        for (name, path) in [
            ("USERPROFILE", profile.to_path_buf()),
            ("APPDATA", roaming_app_data(profile)),
            ("LOCALAPPDATA", profile.join("AppData").join("Local")),
        ] {
            environment.insert(name.into(), path.to_string_lossy().into_owned());
        }
    }
    for name in passthrough {
        if let Some(value) = lookup(source, name, windows) {
            environment.insert(name.into(), value.into());
        }
    }
    environment
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_allowlist() {
        assert_eq!(
            CURSOR_AGENT_ENVIRONMENT_PASSTHROUGH,
            ["PATH", "TERM", "LANG", "LC_ALL", "FORCE_COLOR"]
        );
    }

    #[test]
    fn pins_home_and_store_and_excludes_parent_secrets() {
        let source = BTreeMap::from([
            ("PATH".into(), "/usr/bin".into()),
            ("TERM".into(), "xterm-256color".into()),
            ("LANG".into(), "en_US.UTF-8".into()),
            ("FORCE_COLOR".into(), "1".into()),
            ("HOME".into(), "/host".into()),
            ("AGENT_CLI_CREDENTIAL_STORE".into(), "keychain".into()),
            ("SSH_CONNECTION".into(), "remote".into()),
            ("SSH_CLIENT".into(), "remote".into()),
            ("SSH_TTY".into(), "/dev/tty".into()),
            ("MOSH_SERVER".into(), "1".into()),
            ("VSCODE_SSH_HOST".into(), "remote".into()),
            ("CURSOR_AGENT_CLI_ASSUME_SSH".into(), "1".into()),
            ("SENPI_TRANSPORT_SECRET".into(), "must-not-leak".into()),
        ]);
        assert_eq!(
            environment_for("/accounts/default/home", &source, false),
            BTreeMap::from([
                ("HOME".into(), "/accounts/default/home".into()),
                ("AGENT_CLI_CREDENTIAL_STORE".into(), "file".into()),
                ("PATH".into(), "/usr/bin".into()),
                ("TERM".into(), "xterm-256color".into()),
                ("LANG".into(), "en_US.UTF-8".into()),
                ("FORCE_COLOR".into(), "1".into()),
            ])
        );
    }

    #[test]
    fn absent_variables_are_omitted() {
        let source = BTreeMap::from([("PATH".into(), "/bin".into())]);
        let env = environment_for("/home", &source, false);
        assert_eq!(
            env.keys().map(String::as_str).collect::<Vec<_>>(),
            ["AGENT_CLI_CREDENTIAL_STORE", "HOME", "PATH"]
        );
    }

    #[test]
    fn windows_adds_system_variables_and_moves_the_profile_into_the_account_home() {
        let source = BTreeMap::from([
            ("Path".into(), r"C:\bin".into()),
            ("SYSTEMROOT".into(), r"C:\Windows".into()),
            ("windir".into(), r"C:\Windows".into()),
            ("SystemDrive".into(), "C:".into()),
            ("ComSpec".into(), r"C:\Windows\System32\cmd.exe".into()),
            ("PATHEXT".into(), ".EXE;.CMD".into()),
            ("TEMP".into(), r"C:\Temp".into()),
            ("TMP".into(), r"C:\Temp".into()),
            ("PROCESSOR_ARCHITECTURE".into(), "AMD64".into()),
            ("USERPROFILE".into(), r"C:\Users\host".into()),
            ("APPDATA".into(), r"C:\Users\host\AppData\Roaming".into()),
            ("LOCALAPPDATA".into(), r"C:\Users\host\AppData\Local".into()),
            ("SSH_CONNECTION".into(), "remote".into()),
            ("VSCODE_SSH_HOST".into(), "remote".into()),
            ("SENPI_TRANSPORT_SECRET".into(), "must-not-leak".into()),
        ]);
        let home = Path::new("account").join("home");
        let path = |parts: &[&str]| {
            let mut path = home.clone();
            path.extend(parts);
            path.to_string_lossy().into_owned()
        };
        assert_eq!(
            environment_for(&path(&[]), &source, true),
            BTreeMap::from([
                ("HOME".into(), path(&[])),
                ("AGENT_CLI_CREDENTIAL_STORE".into(), "file".into()),
                ("USERPROFILE".into(), path(&[])),
                ("APPDATA".into(), path(&["AppData", "Roaming"])),
                ("LOCALAPPDATA".into(), path(&["AppData", "Local"])),
                ("PATH".into(), r"C:\bin".into()),
                ("SystemRoot".into(), r"C:\Windows".into()),
                ("windir".into(), r"C:\Windows".into()),
                ("SystemDrive".into(), "C:".into()),
                ("ComSpec".into(), r"C:\Windows\System32\cmd.exe".into()),
                ("PATHEXT".into(), ".EXE;.CMD".into()),
                ("TEMP".into(), r"C:\Temp".into()),
                ("TMP".into(), r"C:\Temp".into()),
                ("PROCESSOR_ARCHITECTURE".into(), "AMD64".into()),
            ])
        );
    }
}
