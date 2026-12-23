//! The process environment as text.

use std::collections::HashMap;
use std::ffi::OsString;

/// The process environment without the pairs that are not UTF-8 (`std::env::vars` panics on them).
pub fn utf8_env() -> HashMap<String, String> {
    utf8_vars(std::env::vars_os())
}

/// The pairs of `vars` whose name and value are both UTF-8.
pub fn utf8_vars(vars: impl IntoIterator<Item = (OsString, OsString)>) -> HashMap<String, String> {
    vars.into_iter()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}
