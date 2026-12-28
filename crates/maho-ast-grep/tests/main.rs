//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

mod extension;
#[cfg(unix)]
mod fake_program;
mod hints;
mod protocol;
mod real_program;
mod resolver;

// Helpers several test modules share, declared once so each file compiles once.
mod common;
