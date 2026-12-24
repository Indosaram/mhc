use maho_support::*;
use serde_json::json;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[test]
fn jsonc_comments_and_trailing_commas_parse() {
    let parsed = parse_jsonc_lenient("{ // c\n \"a\": [1, 2,], /* b */ \"b\": {\"c\": true,}, }");
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(parsed.value, Some(json!({"a": [1, 2], "b": {"c": true}})));
}

#[test]
fn jsonc_reports_every_missing_value_with_offsets() {
    let text = "{\"a\": , \"b\": }";
    let parsed = parse_jsonc_lenient(text);
    assert_eq!(parsed.errors.len(), 2, "{:?}", parsed.errors);
    assert_eq!(parsed.errors[0].offset, 6);
    assert_eq!(parsed.errors[1].offset, text.len() - 1);
    assert!(parse_jsonc(text).is_err());
}

#[test]
fn jsonc_empty_input_has_no_value_and_no_error() {
    let parsed = parse_jsonc_lenient("  // only a comment\n");
    assert!(parsed.value.is_none());
    assert!(parsed.errors.is_empty());
    assert!(parse_jsonc("").is_err());
}

#[test]
fn jsonc_truncated_document_is_an_error() {
    let parsed = parse_jsonc_lenient("{\"agents\":");
    assert!(!parsed.errors.is_empty());
}

#[test]
fn jsonc_strings_and_numbers_decode() {
    let value =
        parse_jsonc(r#"{"s": "a\nb\u00e9\ud83d\ude00", "n": -1.5e2, "i": 42, "k": "한글"}"#)
            .unwrap();
    assert_eq!(
        value,
        json!({"s": "a\nbé😀", "n": -150.0, "i": 42, "k": "한글"})
    );
}

#[test]
fn read_jsonc_file_missing_or_invalid_is_none() {
    let dir = tempfile::tempdir().unwrap();
    assert!(read_jsonc_file(&dir.path().join("missing.jsonc")).is_none());
    let bad = dir.path().join("bad.jsonc");
    std::fs::write(&bad, "{,}").unwrap();
    assert!(read_jsonc_file(&bad).is_none());
    let good = dir.path().join("good.jsonc");
    std::fs::write(&good, "{\"a\":1,}").unwrap();
    assert_eq!(read_jsonc_file(&good), Some(json!({"a": 1})));
}

fn temp_leftovers(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .expect("read temp dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect()
}

#[test]
fn atomic_write_replaces_target() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("t.json");
    std::fs::write(&target, "old").unwrap();
    write_atomically(&target, b"new").unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
    assert!(temp_leftovers(dir.path()).is_empty());
}

#[test]
fn atomic_write_failure_removes_temp_and_keeps_target() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("t.json");
    std::fs::write(&target, "old").unwrap();
    let result = write_atomically_with(&target, b"new", &|step| {
        if step == AtomicStep::Write {
            Err(io::Error::other("disk full"))
        } else {
            Ok(())
        }
    });
    assert!(result.is_err());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    assert!(temp_leftovers(dir.path()).is_empty());
}

#[test]
fn atomic_write_tolerates_einval_fsync() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("t.json");
    write_atomically_with(&target, b"new", &|step| {
        if step == AtomicStep::FsyncFile {
            Err(io::Error::from(io::ErrorKind::InvalidInput))
        } else {
            Ok(())
        }
    })
    .unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
}

#[test]
fn atomic_write_aborts_on_eio_fsync() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("t.json");
    std::fs::write(&target, "old").unwrap();
    // A device I/O error in the platform's own numbering: raw code 5 is EIO on Unix but
    // ERROR_ACCESS_DENIED on Windows (a tolerated kind); ERROR_IO_DEVICE (1117) is the
    // Windows equivalent of EIO.
    #[cfg(windows)]
    const IO_ERROR: i32 = 1117;
    #[cfg(not(windows))]
    const IO_ERROR: i32 = 5;
    let result = write_atomically_with(&target, b"new", &|step| {
        if step == AtomicStep::FsyncFile {
            Err(io::Error::from_raw_os_error(IO_ERROR))
        } else {
            Ok(())
        }
    });
    assert!(result.is_err());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    assert!(temp_leftovers(dir.path()).is_empty());
}

#[test]
fn write_exclusive_refuses_existing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    write_exclusive(&path, b"a").unwrap();
    assert!(write_exclusive(&path, b"b").is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "a");
}

#[cfg(unix)]
#[test]
fn contains_path_rules() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::create_dir_all(dir.path().join("rootx")).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&root, &link).unwrap();
    // symlinked root accepted when candidate is under its real path
    assert!(contains_path(&link, &root.join("sub")));
    // non-existent file under root
    assert!(contains_path(&root, &root.join("sub/new/file.txt")));
    // `..` escape
    assert!(!contains_path(&root, &root.join("sub/../../rootx")));
    // sibling with shared prefix
    assert!(!contains_path(&root, &dir.path().join("rootx")));
    assert!(is_within(&root.join("sub"), &root));
    assert!(contains_path(&root, &root));
}

/// utils.md Delta D1 tree: `T/root/`, `T/other/x`, `T/other/sub`, `T/root/link -> T/other/sub`.
#[cfg(unix)]
fn delta_d1_tree() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("create isolated path fixture");
    let root = dir.path().join("root");
    let other = dir.path().join("other");
    std::fs::create_dir_all(&root).expect("create fixture root");
    std::fs::create_dir_all(other.join("sub")).expect("create symlink target directory");
    std::fs::write(other.join("x"), "x").expect("write outside fixture file");
    std::os::unix::fs::symlink(other.join("sub"), root.join("link"))
        .expect("create escaping fixture symlink");
    (dir, root, other)
}

// utils.md Delta D1 test 1: the symlink is followed before `..`.
#[cfg(unix)]
#[test]
fn delta_d1_symlink_then_parent_escapes_root() {
    let (_dir, root, _other) = delta_d1_tree();
    assert!(!contains_path(&root, &root.join("link/../x")));
}

// utils.md Delta D1 test 2: the same path is inside the link target's parent.
#[cfg(unix)]
#[test]
fn delta_d1_symlink_then_parent_lands_in_target_parent() {
    let (_dir, root, other) = delta_d1_tree();
    assert!(contains_path(&other, &root.join("link/../x")));
    assert!(is_within(&root.join("link/../x"), &other));
}

// utils.md Delta D1 test 3: `..` through a real directory.
#[cfg(unix)]
#[test]
fn delta_d1_parent_through_real_directory_stays_inside() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::write(root.join("b"), "b").unwrap();
    assert!(contains_path(&root, &root.join("a/../b")));
}

// utils.md Delta D1 test 4: a missing path below the root keeps the fallback.
#[cfg(unix)]
#[test]
fn delta_d1_missing_path_under_root_is_inside() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    assert!(contains_path(&root, &root.join("new/file")));
}

// utils.md Delta D1 test 5: `..` out of the root into a sibling.
#[cfg(unix)]
#[test]
fn delta_d1_parent_into_sibling_is_outside() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(dir.path().join("root2")).unwrap();
    std::fs::write(dir.path().join("root2/f"), "f").unwrap();
    assert!(!contains_path(&root, &root.join("../root2/f")));
}

// utils.md Delta D1 test 6: the existing prefix `link/..` resolves through the symlink.
#[cfg(unix)]
#[test]
fn delta_d1_missing_leaf_after_symlink_parent_is_outside() {
    let (_dir, root, other) = delta_d1_tree();
    assert!(!other.join("new").exists());
    assert!(!contains_path(&root, &root.join("link/../new")));
}

// utils.md Delta D1 test 7: `..` in the missing remainder is applied, not kept literally.
#[cfg(unix)]
#[test]
fn delta_d1_parent_in_missing_remainder_is_applied() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    assert!(!contains_path(&root, &root.join("new/../../x")));
    let resolved = canonicalize_lenient(&root.join("new/../../x"));
    assert_eq!(resolved, dir.path().canonicalize().unwrap().join("x"));
}

#[test]
fn file_helpers() {
    assert!(is_markdown_file("a.md", true));
    assert!(!is_markdown_file("a.MD", true));
    assert!(!is_markdown_file(".a.md", true));
    assert!(!is_markdown_file("a.md", false));
}

#[cfg(unix)]
#[test]
fn which_safe_rejects_and_finds() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let tool = dir.path().join("mytool");
    std::fs::write(&tool, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let plain = dir.path().join("plain");
    std::fs::write(&plain, "x").unwrap();
    let search = format!("::{}", dir.path().display());
    assert_eq!(which_safe_in("mytool", &search), Some(tool));
    assert_eq!(which_safe_in("plain", &search), None);
    for bad in ["", ".", "a/b", "a\\b", "..x", "C:tool"] {
        assert_eq!(which_safe_in(bad, &search), None, "{bad}");
    }
}

/// [`ProgramSearch`] with Windows rules on any host and an environment of exactly `env`.
fn with_windows_search<T>(
    env: &[(&str, &str)],
    cwd: &Path,
    run: impl FnOnce(&ProgramSearch<'_>) -> T,
) -> T {
    run(&ProgramSearch {
        env: &|variable: &str| {
            env.iter()
                .find(|(name, _)| *name == variable)
                .map(|(_, value)| OsString::from(value))
        },
        cwd,
        windows: true,
    })
}

fn find_on_windows(name: &str, env: &[(&str, &str)], cwd: &Path) -> Option<PathBuf> {
    with_windows_search(env, cwd, |search| find_program(name, search))
}

fn dir_with_files(files: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("create program fixture directory");
    for file in files {
        std::fs::write(dir.path().join(file), "fixture").expect("write program fixture");
    }
    dir
}

#[test]
fn windows_program_prefers_cmd_over_extensionless_script() {
    let bin = dir_with_files(&["npx", "npx.cmd", "npx.ps1"]);
    let path = bin.path().to_str().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let expected = bin.path().join("npx.cmd");
    let env = [("PATH", path)];
    assert_eq!(
        find_on_windows("npx", &env, cwd.path()),
        Some(expected.clone())
    );
    assert_eq!(
        find_on_windows("npx.cmd", &env, cwd.path()),
        Some(expected.clone())
    );
    assert_eq!(
        with_windows_search(&env, cwd.path(), |search| spawn_program("npx", search)),
        expected.into_os_string()
    );
}

#[test]
fn windows_program_ignores_ps1_and_extensionless_files() {
    let bin = dir_with_files(&["npx.ps1", "tool"]);
    let env = [
        ("PATH", bin.path().to_str().unwrap()),
        ("PATHEXT", ".PS1;.CMD"),
    ];
    for name in ["npx", "npx.ps1", "tool", ""] {
        assert_eq!(find_on_windows(name, &env, bin.path()), None, "{name}");
        assert_eq!(
            with_windows_search(&env, bin.path(), |search| spawn_program(name, search)),
            OsString::from(name)
        );
    }
}

#[test]
fn windows_program_follows_pathext_order_within_each_directory() {
    let first = dir_with_files(&["tool.cmd", "tool.exe", "tool.js"]);
    let second = dir_with_files(&["tool.com", "other.exe"]);
    let path = format!("{};{}", first.path().display(), second.path().display());
    let cwd = tempfile::tempdir().unwrap();
    let find = |name: &str, pathext: &str| {
        find_on_windows(name, &[("PATH", &path), ("PATHEXT", pathext)], cwd.path())
    };
    let cmd = Some(first.path().join("tool.cmd"));
    let exe = Some(first.path().join("tool.exe"));
    assert_eq!(find("tool", ".CMD;.EXE"), cmd);
    assert_eq!(find("tool", ".EXE;.CMD"), exe);
    // .js needs a file association, which starting a process does not use.
    assert_eq!(find("tool", ".JS;.CMD"), cmd);
    // Nothing usable in PATHEXT: the default order, and the first directory still wins.
    assert_eq!(find("tool", ""), exe);
    assert_eq!(find("other", ""), Some(second.path().join("other.exe")));
}

#[test]
fn windows_program_reads_path_and_pathext_in_any_case() {
    let bin = dir_with_files(&["tool.cmd", "tool.exe"]);
    let path = bin.path().to_str().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    for (path_name, pathext_name) in [
        ("Path", "PathExt"),
        ("path", "pathext"),
        ("pATh", "PATHext"),
    ] {
        assert_eq!(
            find_on_windows(
                "tool",
                &[(path_name, path), (pathext_name, ".CMD;.EXE")],
                cwd.path()
            ),
            Some(bin.path().join("tool.cmd")),
            "{path_name} {pathext_name}"
        );
    }
}

#[test]
fn windows_program_accepts_quoted_and_skips_empty_path_entries() {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("a;b");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("tool.cmd"), "fixture").unwrap();
    // Only an empty entry could lead to this file.
    std::fs::write(root.path().join("planted.cmd"), "fixture").unwrap();
    let path = format!(";\"\";\"{}\";", bin.display());
    let env = [("PATH", path.as_str())];
    assert_eq!(
        find_on_windows("tool", &env, root.path()),
        Some(bin.join("tool.cmd"))
    );
    assert_eq!(find_on_windows("planted", &env, root.path()), None);
}

#[test]
fn windows_program_with_separator_resolves_against_cwd() {
    let cwd = tempfile::tempdir().unwrap();
    let bin = cwd.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("tool"), "fixture").unwrap();
    std::fs::write(bin.join("tool.cmd"), "fixture").unwrap();
    let expected = Some(bin.join("tool.cmd"));
    assert_eq!(find_on_windows("./bin/tool", &[], cwd.path()), expected);
    assert_eq!(find_on_windows("bin/tool.cmd", &[], cwd.path()), expected);
    let absolute = bin.join("tool");
    assert_eq!(
        find_on_windows(absolute.to_str().unwrap(), &[], Path::new("")),
        expected
    );
    assert_eq!(find_on_windows("tool", &[], &bin), None);
}

#[cfg(unix)]
#[test]
fn unix_program_name_is_spawned_unchanged() {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir_with_files(&["tool", "plain", "plain.cmd"]);
    let tool = bin.path().join("tool");
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let search = ProgramSearch {
        env: &|variable: &str| (variable == "PATH").then(|| bin.path().into()),
        cwd: bin.path(),
        windows: false,
    };
    assert_eq!(find_program("tool", &search), Some(tool.clone()));
    assert_eq!(find_program("./tool", &search), Some(tool));
    assert_eq!(find_program("plain", &search), None);
    assert_eq!(spawn_program("tool", &search), OsString::from("tool"));
    assert_eq!(spawn_program("./tool", &search), OsString::from("./tool"));
}

/// Started by the wrapper of [`windows_cmd_program_receives_arguments_unchanged`]; without
/// forwarded arguments it prints nothing of interest.
#[cfg(windows)]
#[test]
fn print_forwarded_arguments() {
    println!();
    for argument in args_lossy().skip_while(|arg| arg != "--nocapture").skip(1) {
        println!("argument: {argument}");
    }
}

#[cfg(windows)]
#[test]
fn windows_cmd_program_receives_arguments_unchanged() {
    let bin = tempfile::tempdir().unwrap();
    std::fs::write(
        bin.path().join("forward.cmd"),
        format!(
            "@\"{}\" --exact print_forwarded_arguments --nocapture %*\r\n",
            std::env::current_exe().unwrap().display()
        ),
    )
    .unwrap();
    let program = with_windows_search(
        &[("Path", bin.path().to_str().unwrap())],
        bin.path(),
        |search| spawn_program("forward", search),
    );
    let arguments = ["a b", "100%", "x&y", "\"q\""];
    let output = std::process::Command::new(program)
        .args(arguments)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let received: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("argument: "))
        .collect();
    assert_eq!(received, arguments, "{output:?}");
}

#[test]
fn dir_link_reaches_the_target_and_its_removal_keeps_the_contents() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("file"), "kept").unwrap();
    let link = root.path().join("link");
    // A relative target counts from the directory of the link.
    for link_target in [target.as_path(), Path::new("target")] {
        create_dir_link(link_target, &link).unwrap();
        assert!(is_symlink(&link));
        let stored = std::fs::read_link(&link).unwrap();
        assert_eq!(root.path().join(stored), target);
        assert_eq!(std::fs::read_to_string(link.join("file")).unwrap(), "kept");
        assert_eq!(
            create_dir_link(link_target, &link).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        remove_dir_link(&link).unwrap();
        assert!(!is_symlink(&link));
        assert_eq!(
            std::fs::read_to_string(target.join("file")).unwrap(),
            "kept"
        );
    }
}

#[cfg(windows)]
#[test]
fn dir_link_refuses_a_network_target_and_leaves_nothing_behind() {
    let root = tempfile::tempdir().unwrap();
    let link = root.path().join("link");
    let error = create_dir_link(Path::new(r"\\server\share\folder"), &link).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(!link.exists());
}

#[test]
fn log_hook_is_noop_until_set() {
    log("ignored", None);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink_seen = seen.clone();
    set_log_sink(Some(std::sync::Arc::new(
        move |message: &str, _data: Option<&serde_json::Value>| {
            sink_seen.lock().unwrap().push(message.to_string());
        },
    )));
    log("hello", Some(&json!({"a": 1})));
    set_log_sink(None);
    log("after", None);
    assert_eq!(*seen.lock().unwrap(), vec!["hello".to_string()]);
}

#[test]
fn small_helpers() {
    let a = vec!["x".to_string(), "Y".to_string()];
    let b = vec!["y".to_string(), "x".to_string(), "z".to_string()];
    assert_eq!(merge_unique(&a, &b), vec!["x", "Y", "y", "z"]);
    assert_eq!(merge_unique_ci(&a, &b), vec!["x", "Y", "z"]);
    assert_eq!(format_duration(-5), "0s");
    assert_eq!(format_duration(3_605_000), "1h 0m 5s");
    assert_eq!(format_duration(65_000), "1m 5s");
    assert_eq!(
        extract_semver("tool v1.2.3-beta.1 (build)"),
        Some("1.2.3-beta.1".into())
    );
    assert_eq!(
        extract_semver("started 00:24:25.202 version 4.5.6+abc"),
        Some("4.5.6+abc".into())
    );
    assert_eq!(extract_semver("   "), None);
    assert_eq!(escape_for_double_quotes("a$b\"c;d"), "a\\$b\\\"c\\;d");
    assert!(find_free_port(20000, None).is_ok());
}

/// Runs [`rename_over_with`] from `new` to `target` while `codes` are returned first. Gives the
/// result, the waits and what `target` holds afterwards.
fn rename_with_codes(windows: bool, codes: &[i32]) -> (io::Result<()>, Vec<Duration>, String) {
    let dir = tempfile::tempdir().expect("temp dir");
    let (from, target) = (dir.path().join("new"), dir.path().join("target"));
    std::fs::write(&from, "new").expect("write the new file");
    std::fs::write(&target, "old").expect("write the target");
    let mut codes = codes.iter();
    let mut waits = Vec::new();
    let result = rename_over_with(
        windows,
        || {
            assert!(target.exists(), "the target is never deleted first");
            match codes.next() {
                Some(code) => Err(io::Error::from_raw_os_error(*code)),
                None => std::fs::rename(&from, &target),
            }
        },
        |wait| waits.push(wait),
    );
    let content = std::fs::read_to_string(&target).expect("read the target");
    (result, waits, content)
}

#[test]
fn rename_over_waits_out_windows_sharing_violations() {
    let (result, waits, content) = rename_with_codes(true, &[32, 33, 5]);
    result.unwrap();
    assert_eq!(waits.len(), 3);
    assert_eq!(content, "new");
}

/// The first wait closes the reader, so the second attempt succeeds without any real delay.
#[cfg(windows)]
#[test]
fn rename_over_waits_for_a_reader_that_blocks_the_replacement() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    let dir = tempfile::tempdir().unwrap();
    let (from, target) = (dir.path().join("new"), dir.path().join("target"));
    std::fs::write(&from, "new").unwrap();
    std::fs::write(&target, "old").unwrap();
    let mut reader = Some(
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&target)
            .unwrap(),
    );
    let mut waits = 0;
    rename_over_with(
        true,
        || std::fs::rename(&from, &target),
        |_| {
            waits += 1;
            drop(reader.take());
        },
    )
    .unwrap();
    assert_eq!(waits, 1);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
}

#[test]
fn rename_over_returns_other_errors_at_once() {
    for (windows, code) in [(true, 2), (false, 5), (false, 32)] {
        let (result, waits, content) = rename_with_codes(windows, &[code]);
        assert_eq!(result.unwrap_err().raw_os_error(), Some(code));
        assert!(waits.is_empty());
        assert_eq!(content, "old");
    }
}

#[test]
fn rename_over_gives_up_with_the_last_error_and_the_old_target() {
    let mut codes = [32; 100];
    let attempts = rename_with_codes(true, &codes).1.len() + 1;
    codes[attempts - 1] = 5;
    let (result, waits, content) = rename_with_codes(true, &codes);
    assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
    assert!(waits.iter().sum::<Duration>() <= Duration::from_secs(1));
    assert_eq!(content, "old");
}

#[test]
fn replace_file_replaces_and_creates() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("file");
    for bytes in ["first", "second"] {
        replace_file(&target, bytes.as_bytes(), None).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), bytes);
    }
    assert!(temp_leftovers(dir.path()).is_empty());
}

#[test]
fn replace_file_failure_removes_temp_and_keeps_target() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("file");
    std::fs::write(&target, "old").unwrap();
    let error = replace_file_with(&target, b"new", Some(0o600), &|step| match step {
        AtomicStep::Rename => Err(io::Error::from_raw_os_error(2)),
        _ => Ok(()),
    })
    .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(2));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    assert!(temp_leftovers(dir.path()).is_empty());
}

#[cfg(unix)]
#[test]
fn replace_file_keeps_links_and_creates_a_missing_link_target() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    std::fs::create_dir(path("dotfiles")).unwrap();
    symlink("dotfiles/real", path("inner")).unwrap();
    symlink("inner", path("link")).unwrap();
    // The first write finds no target, the second replaces it.
    for bytes in ["first", "second"] {
        replace_file(&path("link"), bytes.as_bytes(), None).unwrap();
        assert!(is_symlink(&path("link")) && is_symlink(&path("inner")));
        assert_eq!(
            std::fs::read_to_string(path("dotfiles/real")).unwrap(),
            bytes
        );
    }
    symlink("missing/real", path("broken")).unwrap();
    let error = replace_file(&path("broken"), b"x", None).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert!(error.to_string().contains("missing/real"), "{error}");
    assert!(is_symlink(&path("broken")));
    // A failed write behind a link names the file that failed, not the link.
    let error = replace_file_with(&path("link"), b"x", None, &|step| match step {
        AtomicStep::Rename => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        _ => Ok(()),
    })
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("dotfiles/real"), "{error}");
}

#[cfg(unix)]
#[test]
fn replace_file_is_private_from_creation_and_sets_the_final_mode() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("file");
    std::fs::write(&target, "old").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
    // No mode keeps the one of the file; a given mode wins.
    for (wanted, expected) in [(None, 0o640), (Some(0o600), 0o600), (Some(0o644), 0o644)] {
        let created = std::cell::Cell::new(None);
        replace_file_with(&target, b"new", wanted, &|step| {
            if step == AtomicStep::Write {
                let temps = temp_leftovers(dir.path());
                created.set(Some(mode(&dir.path().join(&temps[0]))));
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(created.get(), Some(0o600));
        assert_eq!(mode(&target), expected);
    }
}

#[cfg(unix)]
#[test]
fn replace_file_saves_when_the_mount_refuses_chmod() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("file");
    std::fs::write(&target, "old").unwrap();
    let replace = |kind: io::ErrorKind| {
        replace_file_with(&target, b"new", Some(0o644), &|step| match step {
            AtomicStep::SetMode => Err(io::Error::from(kind)),
            _ => Ok(()),
        })
    };
    // Any other failure still keeps the old file.
    assert!(replace(io::ErrorKind::NotFound).is_err());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    replace(io::ErrorKind::PermissionDenied).unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
    let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the file keeps its private creation mode");
    assert!(temp_leftovers(dir.path()).is_empty());
}

type Vars = &'static [(&'static str, &'static str)];

#[test]
fn home_dir_order() {
    let table: [(Vars, Option<&str>, Option<&str>); 6] = [
        (
            &[("HOME", "/h"), ("USERPROFILE", "/u")],
            Some("/a"),
            Some("/h"),
        ),
        (
            &[("HOME", ""), ("USERPROFILE", "/u")],
            Some("/a"),
            Some("/u"),
        ),
        (&[("USERPROFILE", "/u")], None, Some("/u")),
        (&[("HOME", ""), ("USERPROFILE", "")], Some("/a"), Some("/a")),
        (&[], Some("/a"), Some("/a")),
        (&[("HOME", "")], None, None),
    ];
    for (vars, account, expected) in table {
        let home = home_dir_from(
            |name| {
                let (_, value) = vars.iter().find(|(key, _)| *key == name)?;
                Some(OsString::from(value))
            },
            || account.map(PathBuf::from),
        );
        assert_eq!(home.as_deref(), expected.map(Path::new), "{vars:?}");
    }
}

#[cfg(unix)]
#[test]
fn utf8_vars_skips_pairs_that_are_not_utf8() {
    use std::os::unix::ffi::OsStringExt;
    let bad = || OsString::from_vec(vec![0xFF]);
    let vars = utf8_vars([
        (OsString::from("GOOD"), OsString::from("한글")),
        (OsString::from("VALUE"), bad()),
        (bad(), OsString::from("name")),
    ]);
    assert_eq!(vars.len(), 1);
    assert_eq!(vars["GOOD"], "한글");
}

#[cfg(unix)]
#[test]
fn utf8_vars_keeps_the_utf8_folders_of_a_path() {
    use std::os::unix::ffi::OsStringExt;
    let path = |bytes: &[u8]| {
        utf8_vars([(OsString::from("PATH"), OsString::from_vec(bytes.to_vec()))]).remove("PATH")
    };
    assert_eq!(
        path(b"/usr/bin:/opt/\xff/bin:/bin").as_deref(),
        Some("/usr/bin:/bin")
    );
    // Not an empty PATH, which means the current folder.
    assert_eq!(path(b"/opt/\xff/bin"), None);
}

#[cfg(unix)]
#[test]
fn utf8_args_name_the_argument_that_is_not_utf8() {
    use std::os::unix::ffi::OsStringExt;
    let good = || OsString::from("한글");
    assert_eq!(
        utf8_args_from([good(), good()]),
        Ok(vec!["한글".to_owned(), "한글".to_owned()])
    );
    assert_eq!(
        utf8_args_from([good(), OsString::from_vec(b"a\xffb".to_vec())]),
        Err("Argument 2 is not valid UTF-8: a\u{FFFD}b".to_owned())
    );
}

#[test]
fn decode_text_reads_utf8_and_marked_utf16() {
    let text = "a한😀";
    let utf16 = |mark: [u8; 2], bytes: fn(u16) -> [u8; 2]| -> Vec<u8> {
        mark.into_iter()
            .chain(text.encode_utf16().flat_map(bytes))
            .collect()
    };
    for bytes in [
        text.as_bytes().to_vec(),
        ["\u{FEFF}", text].concat().into_bytes(),
        utf16([0xFF, 0xFE], u16::to_le_bytes),
        utf16([0xFE, 0xFF], u16::to_be_bytes),
    ] {
        assert_eq!(decode_text(&bytes).as_deref(), Ok(text), "{bytes:?}");
    }
    assert_eq!(decode_text(b"").as_deref(), Ok(""));
}

#[test]
fn decode_text_refuses_damaged_text() {
    let table: [(&[u8], NotText); 6] = [
        // CP949 for one Hangul syllable.
        (b"ab\xC7\xD1", NotText::InvalidUtf8 { offset: 2 }),
        (b"\xEF\xBB\xBFa\xFF", NotText::InvalidUtf8 { offset: 4 }),
        (b"\xFF\xFEa", NotText::OddUtf16Length),
        (b"\xFE\xFF\x00a\x00", NotText::OddUtf16Length),
        (b"\xFF\xFE\x00\xD8", NotText::LoneSurrogate),
        (b"\xFE\xFF\xDC\x00\x00a", NotText::LoneSurrogate),
    ];
    for (bytes, expected) in table {
        assert_eq!(decode_text(bytes), Err(expected), "{bytes:?}");
    }
}
