//! The in-session onboarding tour (spec `docs/cleanroom/specs/profile-config-onboarding.md` §4):
//! state files and claim, first-launch messages, the background history message, the three
//! `onboarding` tools, and the `omo.onboarding.*` RPCs. Separate from the setup wizard, which
//! runs before any session when no model is usable.

pub mod desktop;
pub mod extension;
pub mod run;
pub mod scan;
pub mod state;
pub mod text;
pub mod tools;
pub mod understand;

pub use extension::{Shared, TourExtension, TourSettings};
pub use run::{Environment, HistorySettings, MessageSink, Tour, TourConfig, Welcome};
pub use scan::{Redact, ScanOptions, Source, default_homes};
pub use state::{ProcessProbe, TourState, state_dir};
pub use tools::{ApplyOutcome, FactApplier, FactRecord};
pub use understand::{ModelFuture, ModelSource, TourModel, UnderstandLimits};
