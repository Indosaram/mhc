//! Host-agnostic core of the `apply_patch` tool, split out of the `gpt-apply-patch` builtin
//! extension (the senpi parity ledger stays with `maho-ext-gpt-apply-patch`): the patch parsers, the
//! tool-argument normalizer, the atomic applier, previews and failure-recovery text. It carries no
//! terminal or extension-host UI, so the memory engine can apply patches without linking the TUI;
//! the extension re-exports every module under its original path.
pub mod apply;
pub mod errors;
pub mod params;
pub mod parser;
pub mod patch_diff;
pub mod patch_replace;
pub mod preview;
pub mod preview_format;
pub mod recovery;
pub mod seek_sequence;
pub mod streaming_parser;
pub mod streaming_render;
pub mod text;
pub mod types;
pub mod workspace;
pub use maho_tools::line_endings;
