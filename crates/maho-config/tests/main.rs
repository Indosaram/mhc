//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file. hot_reload_log.rs is the
//! exception: it is a target of its own, for the reason given in Cargo.toml.

mod advisories;
mod ext;
mod load;
mod migrate;
mod user_only_keys;
mod writer;

// Helpers several test modules share, declared once so each file compiles once.
mod common;
