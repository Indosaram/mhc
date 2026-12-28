//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

mod protocol;
#[cfg(unix)]
mod runner_unix;
mod tools;
#[cfg(windows)]
mod windows_runner;

// Helpers several test modules share, declared once so each file compiles once.
mod common;
