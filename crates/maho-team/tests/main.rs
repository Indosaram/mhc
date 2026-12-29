//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

mod ancestry;
mod session;
mod task_send;
mod team;
