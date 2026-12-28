//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

mod conformance_replay;
mod method_allowlist;
#[cfg(target_os = "macos")]
mod release_helper;
#[cfg(unix)]
mod serve;
#[cfg(unix)]
mod serve_oneshot;
mod stdio;
mod stdio_headless;
mod stop_path;

// Helpers several test modules share, declared once so each file compiles once.
mod common;
