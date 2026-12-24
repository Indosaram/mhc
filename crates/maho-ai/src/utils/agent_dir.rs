//! Where the provider code of this crate keeps its small state files. `maho-core` resolves the same
//! folder for everything else, but depends on this crate.

use std::path::PathBuf;

/// The variables that move the agent folder, in the order `maho-core` reads them, then the unbranded
/// one of upstream's Cursor and Kimi code.
pub(crate) const VARIABLES: [&str; 5] = [
    "MAHO_CODING_AGENT_DIR",
    "SENPI_CODING_AGENT_DIR",
    "PI_CODING_AGENT_DIR",
    "OMO_CODING_AGENT_DIR",
    "CODING_AGENT_DIR",
];

/// The agent folder: the first of `VARIABLES` that is set, else `~/.omo/agent`. A leading `~` stands
/// for the home folder, a Git Bash drive path (`/c/x`) for `C:\x` on Windows, and a value that is set but
/// empty means the default.
///
/// `None` when there is no home folder: the caller then keeps its state in memory, because any other
/// folder would be the project the user works in.
pub fn agent_dir(lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    agent_dir_with_home(cfg!(windows), &lookup, || home_dir(&lookup))
}

fn agent_dir_with_home(
    windows: bool,
    lookup: impl Fn(&str) -> Option<String>,
    home: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let Some(configured) = VARIABLES
        .into_iter()
        .find_map(lookup)
        .filter(|value| !value.is_empty())
    else {
        return home().map(|home| home.join(".omo").join("agent"));
    };
    let configured = if windows {
        native_path(&configured)
    } else {
        configured
    };
    if configured == "~" {
        return home();
    }
    let under_home = configured
        .strip_prefix("~/")
        .or_else(|| configured.strip_prefix("~\\").filter(|_| windows));
    match under_home {
        Some(rest) => home().map(|home| home.join(rest)),
        None => Some(PathBuf::from(configured)),
    }
}

/// A Git Bash, Cygwin or WSL drive path as Windows spells it.
#[cfg(not(target_arch = "wasm32"))]
fn native_path(path: &str) -> String {
    maho_support::normalize_windows_shell_path(path)
}

/// A browser has no drives.
#[cfg(target_arch = "wasm32")]
fn native_path(path: &str) -> String {
    path.to_owned()
}

/// The home folder that `lookup` names, else the one of the operating-system account.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn home_dir(lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    maho_support::home_dir_from(
        |name| lookup(name).map(Into::into),
        maho_support::account_home,
    )
}

/// A browser has no home folder.
#[cfg(target_arch = "wasm32")]
pub(crate) fn home_dir(_lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    type Vars<'a> = &'a [(&'a str, &'a str)];

    fn lookup(vars: Vars<'_>) -> impl Fn(&str) -> Option<String> {
        move |name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn the_folder_follows_the_variables() {
        let cases: [(Vars<'_>, &str); 10] = [
            (&[("HOME", "/home/u")], "/home/u/.omo/agent"),
            (&[("USERPROFILE", "/profile")], "/profile/.omo/agent"),
            (
                &[("HOME", ""), ("USERPROFILE", "/profile")],
                "/profile/.omo/agent",
            ),
            (
                &[("HOME", "/home/u"), ("MAHO_CODING_AGENT_DIR", "/maho")],
                "/maho",
            ),
            (
                &[
                    ("SENPI_CODING_AGENT_DIR", "/senpi"),
                    ("MAHO_CODING_AGENT_DIR", "/maho"),
                    ("CODING_AGENT_DIR", "/plain"),
                ],
                "/maho",
            ),
            (&[("SENPI_CODING_AGENT_DIR", "/senpi")], "/senpi"),
            (&[("CODING_AGENT_DIR", "/plain/")], "/plain"),
            (
                &[("HOME", "/home/u"), ("MAHO_CODING_AGENT_DIR", "")],
                "/home/u/.omo/agent",
            ),
            (
                &[("HOME", "/home/u"), ("MAHO_CODING_AGENT_DIR", "~/mine")],
                "/home/u/mine",
            ),
            (
                &[("HOME", "/home/u"), ("MAHO_CODING_AGENT_DIR", "~")],
                "/home/u",
            ),
        ];
        for (vars, expected) in cases {
            assert_eq!(
                agent_dir(lookup(vars)),
                Some(PathBuf::from(expected)),
                "{vars:?}"
            );
        }
    }

    #[test]
    fn a_git_bash_drive_path_is_converted_on_windows_only() {
        let resolve = |windows, value| {
            agent_dir_with_home(windows, lookup(&[("MAHO_CODING_AGENT_DIR", value)]), || {
                None
            })
        };
        assert_eq!(
            resolve(true, "/c/Users/u/agent"),
            Some(PathBuf::from(r"C:\Users\u\agent"))
        );
        assert_eq!(resolve(true, r"D:\agent"), Some(PathBuf::from(r"D:\agent")));
        assert_eq!(
            resolve(false, "/c/Users/u/agent"),
            Some(PathBuf::from("/c/Users/u/agent"))
        );
    }

    #[test]
    fn without_a_home_only_an_explicit_folder_counts() {
        let resolve = |vars: Vars<'_>| agent_dir_with_home(false, lookup(vars), || None);
        assert_eq!(resolve(&[]), None);
        assert_eq!(resolve(&[("MAHO_CODING_AGENT_DIR", "~/mine")]), None);
        assert_eq!(
            resolve(&[("MAHO_CODING_AGENT_DIR", "/maho")]),
            Some(PathBuf::from("/maho"))
        );
    }
}
