//! `mhc ulw-loop`: a session-scoped goal loop whose state lives under
//! `.omo/ulw-loop/<session-id>/` as immutable revision records plus materialized views.

pub mod args;
pub mod batches;
pub mod driver;
pub mod error;
pub mod gate;
pub mod model;
pub mod rules;
pub mod scope;
pub mod store;

pub use error::UlwError;
