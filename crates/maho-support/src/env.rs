//! The process environment and command line as text. `std::env::vars` and `std::env::args` panic on
//! what is not UTF-8, so clippy.toml forbids them and everything reads through this module.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};

/// The process environment without the pairs that are not UTF-8, as [`utf8_vars`] keeps them.
pub fn utf8_env() -> HashMap<String, String> {
    utf8_vars(std::env::vars_os())
}

/// The pairs of `vars` whose name and value are both UTF-8. Of a `PATH` that is not, the folders that
/// are UTF-8 stay: without them no program would be found, and children would get no `PATH` at all.
pub fn utf8_vars(vars: impl IntoIterator<Item = (OsString, OsString)>) -> HashMap<String, String> {
    vars.into_iter()
        .filter_map(|(key, value)| {
            let key = key.into_string().ok()?;
            let value = match value.into_string() {
                Ok(value) => value,
                Err(value) if key.eq_ignore_ascii_case("PATH") => utf8_folders(&value)?,
                Err(_) => return None,
            };
            Some((key, value))
        })
        .collect()
}

/// The UTF-8 folders of a search path. `None` when there are none: an empty `PATH` would mean the
/// current folder.
fn utf8_folders(path: &OsStr) -> Option<String> {
    let folders = std::env::split_paths(path).filter(|folder| folder.to_str().is_some());
    let kept = std::env::join_paths(folders).ok()?.into_string().ok()?;
    (!kept.is_empty()).then_some(kept)
}

/// The variables of this process whose value is not UTF-8, which a map from [`utf8_env`] cannot hold.
/// A child that starts from an empty environment and gets such a map needs them as well; add them
/// before the map, which wins where both name a variable (`PATH`).
///
/// `keep` is the rule the map was filtered with. It judges names, so a variable whose name is not
/// UTF-8 cannot be judged and is left out. So is one that [`crate::process_env::delete`] removed.
pub fn non_utf8_env(keep: impl Fn(&str) -> bool) -> Vec<(String, OsString)> {
    std::env::vars_os()
        .filter(|(_, value)| value.to_str().is_none())
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value)))
        .filter(|(name, _)| !crate::process_env::is_deleted(name) && keep(name))
        .collect()
}

/// Whether two names are the same variable: Windows ignores their case.
pub fn same_name(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

/// The arguments after the program name, or a message that names the first one that is not UTF-8.
pub fn utf8_args() -> Result<Vec<String>, String> {
    utf8_args_from(std::env::args_os().skip(1))
}

/// [`utf8_args`] of the given arguments, counted from 1.
pub fn utf8_args_from(args: impl IntoIterator<Item = OsString>) -> Result<Vec<String>, String> {
    (1..)
        .zip(args)
        .map(|(position, arg): (usize, OsString)| {
            arg.into_string().map_err(|arg| {
                format!(
                    "Argument {position} is not valid UTF-8: {}",
                    arg.to_string_lossy()
                )
            })
        })
        .collect()
}

/// The whole command line, program name first, for callers that only compare or show it: what is not
/// UTF-8 is replaced. Use [`utf8_args`] where an argument is acted on.
pub fn args_lossy() -> impl Iterator<Item = String> {
    std::env::args_os().map(|arg| arg.to_string_lossy().into_owned())
}
