//! Small helpers shared by the MIT harness crates (clean-room rewrite, see `PROVENANCE.md`).
//!
//! Phase 1 surface: JSONC parsing, atomic and exclusive writes, path containment, a
//! process-wide log hook, program lookup and directory links, the home directory, the environment
//! and text files as strict UTF-8, process identity, a clean git environment, plus a few string
//! helpers.

#[cfg(feature = "download")]
pub mod archive;
pub mod atomic;
pub mod dir_link;
#[cfg(feature = "download")]
pub mod download;
pub mod env;
pub mod git_env;
pub mod home;
#[cfg(feature = "http")]
pub mod http;
pub mod jsonc;
pub mod misc;
pub mod paths;
#[cfg(unix)]
pub mod pinned_entry;
pub mod process_env;
pub mod process_probe;
pub mod program;
#[cfg(all(feature = "test-env", unix))]
pub mod test_env;
pub mod text;
pub mod time;

pub use atomic::{
    AtomicStep, is_sharing_violation, rename_over, rename_over_with, replace_file,
    replace_file_with, resolve_replace_target, unique_temp_path, write_atomically,
    write_atomically_with, write_exclusive,
};
pub use dir_link::{create_dir_link, is_missing_symlink_right, remove_dir_link};
pub use env::{args_lossy, non_utf8_env, utf8_args, utf8_args_from, utf8_env, utf8_vars};
pub use git_env::clear_repository_env;
pub use home::{account_home, home_dir, home_dir_from};
pub use jsonc::{JsoncError, JsoncParse, parse_jsonc, parse_jsonc_lenient, read_jsonc_file};
pub use misc::{
    LogSink, escape_for_double_quotes, extract_semver, find_free_port, format_duration, log,
    merge_unique, merge_unique_ci, set_log_sink, which_safe, which_safe_in,
};
pub use paths::{
    canonicalize_lenient, contains_path, is_markdown_file, is_symlink, is_within,
    normalize_lexically, normalize_windows_shell_path, resolve_symlink,
};
pub use program::{ProgramSearch, find_program, is_executable_file, spawn_program};
pub use text::{NotText, decode_text};
pub use time::format_rfc3339_utc;
