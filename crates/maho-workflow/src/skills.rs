//! Skill content for `load_skills` (spec §3.2): a node's named skills are looked up once, at
//! node creation, and their `SKILL.md` body is prepended to the stored prompt. The implementation
//! lives in `maho_task::skills`, shared with the `task` tool's `load_skills` parameter.
pub use maho_task::skills::*;
