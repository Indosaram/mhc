//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file. profile_log.rs is the
//! exception: it is a target of its own, for the reason given in Cargo.toml.

mod delta_5152;
mod delta_5152_d6;
mod delta_5152_d7;
mod profile_restore;
mod select;
