//! Process-environment writes for the CLI entry point.
//!
//! senpi assigns `process.env` at startup (`cli.ts`, `cli-main.ts`, `main.ts`): the agent markers,
//! the brand scrub, offline mode and the HTTP proxy. Child processes and HTTP clients read the real
//! process environment, so an in-memory overlay cannot reproduce that. Edition 2024 makes
//! `std::env::set_var` unsafe and the workspace forbids unsafe code; this edition-2021 crate keeps
//! the calls safe. The caller must apply updates only while the process is single-threaded.
//!
//! `std_handles` is the other piece of process state set at startup. It lives here because the launcher
//! needs it too and must not link the heavier crates.

use std::collections::HashMap;

/// Make the process environment equal `next`, given the `current` snapshot: remove the keys that are
/// absent from `next`, and set the keys that are new or have changed.
pub fn apply(current: &HashMap<String, String>, next: &HashMap<String, String>) {
    for key in current.keys() {
        if !next.contains_key(key) {
            std::env::remove_var(key);
        }
    }
    for (key, value) in next {
        if current.get(key) != Some(value) {
            std::env::set_var(key, value);
        }
    }
}

/// `delete process.env[name]` for each name, whatever its value is; [`apply`] sees only values that are UTF-8.
pub fn remove<'a>(names: impl IntoIterator<Item = &'a str>) {
    for name in names {
        std::env::remove_var(name);
    }
}

pub mod env_scrub;
pub mod std_handles;
