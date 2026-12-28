//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

mod lifecycle;
mod receipts;
// The path keeps the file's own `mod stub;` at tests/stub/mod.rs.
#[path = "registration.rs"]
mod registration;
mod shipped_copy;
mod turn_outcome;
mod vectors;
