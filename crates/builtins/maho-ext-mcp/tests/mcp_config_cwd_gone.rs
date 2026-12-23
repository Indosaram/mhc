//! `--mcp-config` with the working directory gone. Its own test binary: the test changes the
//! process cwd, which would race the relative paths of tests sharing a process.
#![cfg(unix)]

use maho_ext_api::FlagValue;
use maho_ext_mcp::config::mcp_config_file;

/// A relative value cannot be resolved without a cwd; it may be a pasted token, so it is not echoed.
#[test]
fn a_value_is_not_echoed_when_the_cwd_is_gone() {
    let gone = tempfile::tempdir().unwrap();
    std::env::set_current_dir(gone.path()).unwrap();
    drop(gone);
    let error = mcp_config_file(&FlagValue::String("sk-live-bare-token".into())).unwrap_err();
    assert!(
        error.0.starts_with("--mcp-config <value omitted>:"),
        "{}",
        error.0
    );
    assert!(!error.0.contains("sk-live-bare-token"), "{}", error.0);
}
