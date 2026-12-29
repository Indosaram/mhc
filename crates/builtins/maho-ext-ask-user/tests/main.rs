//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

mod family;
mod format;
mod native_question;
mod native_renderers;
mod params;
mod pending;
mod pending_cases;
mod pending_timer;
mod resume;
mod schema;
