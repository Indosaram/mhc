//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

mod evidence;
mod faux_hooks;
mod plan_continuation;
mod session_hook;
