//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

#[cfg_attr(
    not(target_os = "linux"),
    allow(unused_imports, dead_code, reason = "several cases are Linux-only")
)]
mod cow_backends;
mod isolation;
