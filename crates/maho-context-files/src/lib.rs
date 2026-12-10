//! Hierarchical project context files (`AGENTS.md`) for mhc (spec
//! `docs/cleanroom/specs/init-deep.md`): analysis, directory choice, plan, prompts, generation
//! through a model runner, the `/init-deep` command and the session-start init-deep advisor
//! (`docs/cleanroom/specs/profile-config-onboarding.md` §6).

pub mod advisor;
pub mod advisor_state;
pub mod analyze;
pub mod cli;
pub mod coverage;
pub mod extension;
pub mod generate;
pub mod plan;
pub mod prompt;
pub mod repo;
pub mod snapshot;

pub use analyze::{Analysis, DirFacts, analyze, project_root};
pub use extension::ContextFilesExtension;
pub use generate::{ChildRunner, Outcome, Report, Runner, generate};
pub use plan::{Action, Plan, Settings, Target, choose, plan};
