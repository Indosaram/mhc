use maho_codemode::tool::{runtime_label::*, types::EvalLanguage};

#[test]
fn contracts_home_with_separator_boundary() {
    assert_eq!(
        minify_path("/Users/developer", "/Users/dev"),
        "/Users/developer"
    );
    assert_eq!(minify_path("/Users/dev", "/Users/dev"), "~");
}
#[test]
fn middle_path_retains_tail_and_head() {
    let minified = minify_path(
        "/opt/homebrew/Cellar/node-runtime/26.7.0_1/libexec/bin/node",
        "/Users/dev",
    );
    assert!(minified.starts_with("/opt/"));
    assert!(minified.ends_with("/bin/node"));
    assert!(minified.chars().count() <= 40);
}
#[test]
fn oversized_segment_caps_codepoints() {
    let minified = minify_path(&format!("/tmp/{}", "가".repeat(80)), "");
    assert_eq!(minified.chars().count(), 40);
    assert!(minified.ends_with(&"가".repeat(39)));
}
#[test]
fn windows_home_contracts() {
    // A Windows home contracts only at a separator boundary, exactly like a POSIX one.
    assert_eq!(
        minify_path(
            r"C:\Users\dev\AppData\Local\Programs\nodejs\node.exe",
            r"C:\Users\dev"
        ),
        r"~\AppData\Local\Programs\nodejs\node.exe"
    );
    assert_eq!(minify_path(r"C:\Users\dev", r"C:\Users\dev"), "~");
    assert_eq!(
        minify_path(r"C:\Users\developer", r"C:\Users\dev"),
        r"C:\Users\developer",
        "a prefix that is not a whole segment must not contract"
    );
}

#[test]
fn oversized_windows_path_caps_codepoints_and_keeps_the_tail() {
    let long = format!(
        r"C:\Users\dev\{}",
        (0..12)
            .map(|index| format!("segment-number-{index}"))
            .collect::<Vec<_>>()
            .join(r"\")
    );
    let minified = minify_path(&long, r"C:\Users\dev");
    assert!(minified.chars().count() <= 40, "{minified}");
    assert!(
        minified.starts_with(r"~\"),
        "home contracts to ~ and the tail branch keeps the \\ separator: {minified}"
    );
    assert!(
        minified.ends_with("segment-number-11"),
        "keeps the last segment: {minified}"
    );
    assert!(
        !minified.contains(r"C:\Users\dev\segment-number-0"),
        "drops the middle: {minified}"
    );
}
#[test]
fn runtime_badge_distinguishes_javascript_hosts() {
    assert!(format_runtime_badge(EvalLanguage::Js, "bun", "1.4.0", None, "").starts_with("bun "));
    assert_eq!(
        format_runtime_badge(EvalLanguage::Js, "bun", "1.4.0", None, ""),
        "bun 1.4.0"
    );
}
