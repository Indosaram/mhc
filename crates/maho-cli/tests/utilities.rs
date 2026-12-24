use maho_cli::cli::auth_command::{AuthCommandKind, parse_auth_command};
fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).to_owned()).collect()
}
#[cfg(unix)]
#[test]
fn open_free_resolution_applies_parent_after_symlink() {
    use maho_cli::utils::paths::*;
    let root = tempfile::tempdir().unwrap();
    let outside = root.path().join("outside");
    std::fs::create_dir_all(outside.join("dir")).unwrap();
    std::os::unix::fs::symlink(outside.join("dir"), root.path().join("jump")).unwrap();
    std::os::unix::fs::symlink("jump/../secret", root.path().join("entry")).unwrap();
    assert_eq!(
        realpath_without_open_strict(&root.path().join("entry").to_string_lossy()).unwrap(),
        std::fs::canonicalize(&outside)
            .unwrap()
            .join("secret")
            .to_string_lossy()
    );
}
#[cfg(unix)]
#[test]
fn open_free_strict_resolution_rejects_symlink_loop() {
    let root = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("loop", root.path().join("loop")).unwrap();
    assert!(
        maho_cli::utils::paths::realpath_without_open_strict(
            &root.path().join("loop").to_string_lossy()
        )
        .is_err()
    );
}
#[test]
fn syntax_html_uses_innermost_scope_and_prefix_fallback() {
    use maho_cli::utils::syntax_highlight::*;
    let mut theme = HighlightTheme::new();
    theme.insert("string".to_owned(), Box::new(|text| format!("[{text}]")));
    theme.insert("default".to_owned(), Box::new(|text| format!("({text})")));
    assert_eq!(
        render_highlighted_html(
            "plain<span class='hljs-string.special'>a&amp;<span>b</span></span>",
            &theme
        ),
        "(plain)[a&][b]"
    );
    assert_eq!(
        render_highlighted_html("<spanish>x</span>", &HighlightTheme::new()),
        "<spanish>x"
    );
}
#[test]
fn clipboard_osc52_payload_is_bounded() {
    assert_eq!(
        maho_cli::utils::clipboard::osc52_sequence("abc").as_deref(),
        Some("\x1b]52;c;YWJj\x07")
    );
    assert!(maho_cli::utils::clipboard::osc52_sequence(&"x".repeat(75_001)).is_none());
}
#[tokio::test]
async fn clipboard_command_reads_and_enforces_maximum_without_desktop_access() {
    use maho_cli::utils::clipboard_command::*;
    // A shell builtin, not an interpreter: the test is about the output and the buffer cap, and a
    // cold `node` start alone can outlast the command's 3 s budget on a loaded Windows host. `set /p`
    // with no input prints its prompt without a newline and fails, so the line ends in `exit 0`.
    let (cmd, args_abc, args_abcd): (&str, &[&str], &[&str]) = if cfg!(windows) {
        (
            "cmd",
            &["/d", "/c", "<nul set /p =abc&exit 0"],
            &["/d", "/c", "<nul set /p =abcd&exit 0"],
        )
    } else {
        ("printf", &["abc"], &["abcd"])
    };
    assert_eq!(
        run_clipboard_command(cmd, args_abc, Default::default()).await,
        Some(b"abc".to_vec())
    );
    assert!(
        run_clipboard_command(
            cmd,
            args_abcd,
            ClipboardCommandOptions {
                max_buffer_bytes: Some(3),
                ..Default::default()
            }
        )
        .await
        .is_none()
    );
}
#[test]
fn auth_help_recognizes_help_before_kind_validation() {
    use maho_cli::cli::auth_command::*;
    assert!(is_auth_command_help(&args(&["auth"])));
    assert!(is_auth_command_help(&args(&["auth", "invalid", "-h"])));
    assert!(!is_auth_command_help(&args(&["auth", "check"])));
}
#[test]
fn help_cache_invalidates_when_discovery_inputs_appear() {
    use maho_cli::cli::help_flags_cache::*;
    let home = tempfile::tempdir().unwrap();
    let scope = HelpFlagsScope {
        cwd: home.path().join("project"),
        agent_dir: home.path().join("agent"),
        cli_extension_paths: Vec::new(),
        switches: Default::default(),
        project_trusted: false,
    };
    let flags = vec![serde_json::json!({"name":"native","type":"boolean"})];
    write_help_flags_cache(&scope, &flags, &[], "1.0");
    assert_eq!(read_help_flags_cache(&scope, "1.0"), Some(flags));
    assert!(read_help_flags_cache(&scope, "2.0").is_none());
    std::fs::write(scope.agent_dir.join("settings.json"), "{}").unwrap();
    assert!(read_help_flags_cache(&scope, "1.0").is_none());
}
/// `--no-mcp` leaves the MCP extension's own flags out of `--help`, so its answer is cached apart.
#[test]
fn help_cache_keeps_each_extension_switch_apart() {
    use maho_cli::cli::{default_extensions::ExtensionSwitches, help_flags_cache::*};
    let home = tempfile::tempdir().unwrap();
    let scope = |switches| HelpFlagsScope {
        cwd: home.path().join("project"),
        agent_dir: home.path().join("agent"),
        cli_extension_paths: Vec::new(),
        switches,
        project_trusted: false,
    };
    let flags = vec![serde_json::json!({"name":"mcp-config","type":"string"})];
    write_help_flags_cache(&scope(ExtensionSwitches::default()), &flags, &[], "1.0");
    for switches in [
        ExtensionSwitches {
            no_mcp: true,
            ..Default::default()
        },
        ExtensionSwitches {
            no_memory: true,
            ..Default::default()
        },
    ] {
        assert!(read_help_flags_cache(&scope(switches), "1.0").is_none());
    }
}
#[test]
fn help_cache_records_the_running_binary_as_an_input() {
    use maho_cli::cli::help_flags_cache::*;
    let home = tempfile::tempdir().unwrap();
    let scope = HelpFlagsScope {
        cwd: home.path().join("project"),
        agent_dir: home.path().join("agent"),
        cli_extension_paths: Vec::new(),
        switches: Default::default(),
        project_trusted: true,
    };
    let flags = vec![serde_json::json!({"name":"native","type":"boolean"})];
    write_help_flags_cache(&scope, &flags, &[], "1.0");
    let path = scope.agent_dir.join("cache/help-flags.json");
    let mut file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let executable = std::env::current_exe().unwrap();
    let entry = file["scopes"]
        .as_object_mut()
        .unwrap()
        .values_mut()
        .next()
        .unwrap();
    let input = entry["inputs"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|input| input["path"] == serde_json::json!(executable))
        .expect("the running binary is a cache input");
    // A cache written by another build of the same version no longer answers.
    input["state"] = serde_json::json!("f:0:0");
    std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
    assert!(read_help_flags_cache(&scope, "1.0").is_none());
}
#[test]
fn help_cache_keeps_the_file_when_the_scope_entry_is_unchanged() {
    use maho_cli::cli::help_flags_cache::*;
    let home = tempfile::tempdir().unwrap();
    let scope = HelpFlagsScope {
        cwd: home.path().join("project"),
        agent_dir: home.path().join("agent"),
        cli_extension_paths: Vec::new(),
        switches: Default::default(),
        project_trusted: true,
    };
    let flags = vec![serde_json::json!({"name":"native","type":"boolean"})];
    write_help_flags_cache(&scope, &flags, &[], "1.0");
    let path = scope.agent_dir.join("cache/help-flags.json");
    let mut file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    file["marker"] = serde_json::json!(true);
    std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
    write_help_flags_cache(&scope, &flags, &[], "1.0");
    let kept: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(kept["marker"], true);
    let changed = vec![serde_json::json!({"name":"other","type":"boolean"})];
    write_help_flags_cache(&scope, &changed, &[], "1.0");
    let rewritten: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(rewritten.get("marker").is_none());
    assert_eq!(read_help_flags_cache(&scope, "1.0"), Some(changed));
}
#[test]
fn help_cache_keeps_more_than_eight_scopes() {
    use maho_cli::cli::help_flags_cache::*;
    let home = tempfile::tempdir().unwrap();
    let scope = |index: usize| HelpFlagsScope {
        cwd: home.path().join(format!("project-{index}")),
        agent_dir: home.path().join("agent"),
        cli_extension_paths: Vec::new(),
        switches: Default::default(),
        project_trusted: true,
    };
    let flags = vec![serde_json::json!({"name":"native","type":"boolean"})];
    for index in 0..12 {
        write_help_flags_cache(&scope(index), &flags, &[], "1.0");
    }
    for index in 0..12 {
        assert_eq!(
            read_help_flags_cache(&scope(index), "1.0"),
            Some(flags.clone())
        );
    }
}
#[test]
fn ansi_strips_color_and_osc_sequences() {
    assert_eq!(
        maho_cli::utils::ansi::strip_ansi("\x1b[31mred\x1b[0m\x1b]52;c;data\x07"),
        "red"
    );
}
#[test]
fn exif_absent_preserves_pixels() {
    use maho_cli::utils::exif_orientation::*;
    let pixels = [1, 2, 3, 255, 4, 5, 6, 255];
    assert_eq!(get_exif_orientation(b"not an image"), 1);
    assert_eq!(
        apply_exif_orientation(&pixels, 2, 1, b""),
        (pixels.to_vec(), 2, 1)
    );
}
#[test]
fn auth_options_are_removed_from_provider_args() {
    let command = parse_auth_command(&args(&[
        "auth",
        "check",
        "--json",
        "--no-refresh",
        "--provider",
        "xai",
    ]))
    .unwrap()
    .unwrap();
    assert!(command.json && command.no_refresh);
    assert_eq!(command.args, args(&["--provider", "xai"]));
}
#[test]
fn bearer_minimum_expiry_is_in_milliseconds() {
    let command = parse_auth_command(&args(&[
        "auth",
        "print-bearer-token",
        "--min-expiry",
        "30m",
    ]))
    .unwrap()
    .unwrap();
    assert!(command.kind == AuthCommandKind::BearerToken);
    assert_eq!(command.min_expiry_ms, Some(1_800_000));
}
#[test]
fn auth_rejects_flags_for_wrong_kind() {
    assert!(parse_auth_command(&args(&["auth", "print-api-key", "--json"])).is_err());
    assert!(parse_auth_command(&args(&["auth", "check", "--min-expiry", "1h"])).is_err());
}
#[test]
fn html_decodes_named_and_numeric_prefix_entities() {
    use maho_cli::utils::html::*;
    assert_eq!(decode_html_entity("amp").as_deref(), Some("&"));
    assert_eq!(decode_html_entity("#x1f600").as_deref(), Some("😀"));
    assert_eq!(decode_html_entity("#65tail").as_deref(), Some("A"));
    assert!(decode_html_entity("#-1").is_none());
    let entity = decode_html_entity_at("😀&amp;", 2).unwrap();
    assert_eq!(entity.length, 5);
    assert_eq!(entity.text, "&");
}
#[tokio::test]
async fn sleep_cancels_on_signal() {
    let controller = maho_ai::utils::abort::AbortController::new();
    controller.abort(None);
    assert!(
        maho_cli::utils::sleep::sleep(60_000, Some(&controller.signal()))
            .await
            .is_err()
    );
}
#[test]
fn html_entities_follow_js_parse_int_and_utf16_offsets() {
    use maho_cli::utils::html::*;
    assert_eq!(
        decode_html_entity("#x0x41").as_deref(),
        Some("A"),
        "parseInt(text, 16) skips a 0x prefix"
    );
    assert_eq!(decode_html_entity("#X41").as_deref(), Some("A"));
    assert_eq!(
        decode_html_entity("#x110000"),
        None,
        "beyond the last code point"
    );
    assert_eq!(
        decode_html_entity("nbsp"),
        None,
        "only the five named entities"
    );
    let text = "\u{e9}&lt;x";
    let entity = decode_html_entity_at(text, 1).expect("entity after a non-ASCII character");
    assert_eq!((entity.text.as_str(), entity.length), ("<", 4));
    assert!(
        decode_html_entity_at("&abcdefghijklmnopq;", 0).is_none(),
        "more than 16 units to the semicolon"
    );
    assert!(decode_html_entity_at("&amp", 0).is_none(), "no semicolon");
}
