//! Single integration-test binary for this crate: each file under tests/ is one module, so
//! the crate links one test executable instead of one per file.

mod config_limits;
mod control;
mod delivery;
mod delta_5152;
mod eval_handles;
mod transport_cap;
