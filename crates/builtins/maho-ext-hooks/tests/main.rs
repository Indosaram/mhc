//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

#[cfg(feature = "claude-plugins")]
mod claude_plugins;
mod faux_hooks;
