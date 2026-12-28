//! Main integration-test binary for this crate: each file under tests/ is one module, so the crate
//! links one test executable instead of one per file. Only `fake_browser.rs` is a target of its own
//! (see Cargo.toml).

mod desktop_daemon;
mod omowright_live;
mod real_browser;
