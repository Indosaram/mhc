//! The `gpt-apply-patch` builtin extension: the `apply_patch` tool definition, its registration and
//! the themed renderers. The patch engine (parsers, applier, previews) lives in `maho-apply-patch`;
//! its modules are re-exported here under their original paths.
pub use maho_apply_patch::{
    apply, errors, line_endings, parser, patch_diff, patch_replace, preview, preview_format,
    recovery, seek_sequence, streaming_parser, streaming_render, text, types, workspace,
};
pub mod constants;
pub mod extension;
pub mod index;
pub mod params;
pub mod render;
pub mod tool;
