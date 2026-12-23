//! The user's home directory.

use std::ffi::OsString;
use std::path::PathBuf;

/// The home directory: a non-empty `HOME`, else a non-empty `USERPROFILE`, else the home of the
/// operating-system account. The order is the same on every system, because omo shares `~/.omo`.
pub fn home_dir() -> Option<PathBuf> {
    home_dir_from(|name| std::env::var_os(name), account_home)
}

/// [`home_dir`] over a given variable lookup and account home.
pub fn home_dir_from(
    var: impl Fn(&str) -> Option<OsString>,
    account: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(var)
        .find(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(account)
}

/// The home directory of the operating-system account, whatever `HOME` says: the password database
/// on Unix, `USERPROFILE` and then the user's profile on Windows.
pub fn account_home() -> Option<PathBuf> {
    #[cfg(unix)]
    let home = nix::unistd::User::from_uid(nix::unistd::getuid())
        .ok()
        .flatten()
        .map(|user| user.dir);
    #[cfg(not(unix))]
    let home = std::env::home_dir();
    home.filter(|dir| !dir.as_os_str().is_empty())
}
