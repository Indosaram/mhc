use maho_ext_rules::rules::{
    finder::{FinderOptions, RuleDiscoveryCache, find_rule_candidates},
    scanner::{scan_rule_files, scan_rule_tree},
};
use std::{collections::BTreeSet, fs};

#[test]
fn scanner_orders_case_accents_and_punctuation_like_locale_compare() {
    // Given
    let root = tempfile::tempdir().unwrap();
    let expected = ["_x.md", "a.md", "A.md", "e.md", "\u{e9}.md", "z.md"];
    for name in expected {
        fs::write(root.path().join(name), "").unwrap();
    }
    let existing = fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<std::collections::HashSet<_>>();
    let expected = expected
        .into_iter()
        .filter(|name| existing.contains(*name))
        .collect::<Vec<_>>();
    // When
    let files = scan_rule_files(root.path(), None, None);
    // Then
    assert_eq!(
        files
            .iter()
            .map(|file| file.path.file_name().unwrap().to_str().unwrap())
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn scanner_excludes_build_directories_and_limits_depth() {
    // Given
    let root = tempfile::tempdir().unwrap();
    for name in ["nested", "dist"] {
        fs::create_dir(root.path().join(name)).unwrap();
    }
    for name in ["a.md", "nested/b.mdc", "dist/c.md", "ignored.txt"] {
        fs::write(root.path().join(name), "").unwrap();
    }
    // When
    let files = scan_rule_files(root.path(), None, Some(0));
    // Then
    assert_eq!(
        files
            .iter()
            .map(|file| file.path.file_name().unwrap().to_str().unwrap())
            .collect::<Vec<_>>(),
        ["a.md"]
    );
    assert_eq!(scan_rule_files(root.path(), None, None).len(), 2);
}

#[test]
#[cfg(unix)]
fn scanner_breaks_symlink_cycles_and_preserves_aliases() {
    // Given
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("a.md"), "").unwrap();
    std::os::unix::fs::symlink(root.path(), root.path().join("cycle")).unwrap();
    std::os::unix::fs::symlink(root.path().join("a.md"), root.path().join("alias.md")).unwrap();
    // When
    let files = scan_rule_files(root.path(), None, None);
    // Then
    assert_eq!(files.len(), 2);
    assert_eq!(
        files[1].real_path,
        fs::canonicalize(root.path().join("a.md")).unwrap()
    );
}

#[test]
fn scan_reports_every_directory_it_read() {
    // Given
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("nested")).unwrap();
    fs::write(root.path().join("nested/a.md"), "").unwrap();
    fs::create_dir(root.path().join("dist")).unwrap();
    // When
    let (files, read) = scan_rule_tree(root.path(), None, None);
    // Then excluded directories are not part of it
    assert_eq!(files.len(), 1);
    assert_eq!(
        read,
        BTreeSet::from([
            fs::canonicalize(root.path()).unwrap(),
            fs::canonicalize(root.path().join("nested")).unwrap(),
        ])
    );
}

#[test]
#[cfg(unix)]
fn scan_reports_an_entry_it_could_not_stat() {
    // Given
    let root = tempfile::tempdir().unwrap();
    let dangling = root.path().join("dangling.md");
    std::os::unix::fs::symlink(root.path().join("missing.md"), &dangling).unwrap();
    // When
    let (files, read) = scan_rule_tree(root.path(), None, None);
    // Then
    assert!(files.is_empty());
    assert_eq!(
        read,
        BTreeSet::from([fs::canonicalize(root.path()).unwrap(), dangling])
    );
}

#[test]
fn discovery_walks_target_ancestors_and_keeps_both_home_single_files() {
    // Given
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("nested")).unwrap();
    fs::write(root.path().join("AGENTS.md"), "").unwrap();
    fs::write(root.path().join("nested/AGENTS.md"), "").unwrap();
    fs::create_dir_all(home.path().join(".config/opencode")).unwrap();
    fs::create_dir(home.path().join(".claude")).unwrap();
    fs::write(home.path().join(".config/opencode/AGENTS.md"), "").unwrap();
    fs::write(home.path().join(".claude/CLAUDE.md"), "").unwrap();
    let disabled = BTreeSet::new();
    let target = root.path().join("nested/file.rs");
    // When
    let files = find_rule_candidates(
        FinderOptions {
            project_root: Some(root.path()),
            target_file: Some(&target),
            home_dir: home.path(),
            disabled_sources: &disabled,
            skip_user_home: false,
        },
        &mut RuleDiscoveryCache::default(),
    );
    // Then
    assert_eq!(files.len(), 4);
    assert_eq!(
        files.iter().map(|file| file.distance).collect::<Vec<_>>(),
        [0, 1, 9999, 9999]
    );
}

#[test]
fn discovery_omits_disabled_sources_and_caches_missing_files() {
    // Given
    let root = tempfile::tempdir().unwrap();
    let disabled = BTreeSet::from(["CLAUDE.md".into()]);
    let mut cache = RuleDiscoveryCache::default();
    let find = |cache: &mut RuleDiscoveryCache| {
        find_rule_candidates(
            FinderOptions {
                project_root: Some(root.path()),
                target_file: None,
                home_dir: root.path(),
                disabled_sources: &disabled,
                skip_user_home: true,
            },
            cache,
        )
    };
    assert!(find(&mut cache).is_empty());
    fs::write(root.path().join("AGENTS.md"), "").unwrap();
    fs::write(root.path().join("CLAUDE.md"), "").unwrap();
    // When
    let files = find(&mut cache);
    // Then
    assert!(files.is_empty());
    assert_eq!(find(&mut RuleDiscoveryCache::default()).len(), 1);
}

#[test]
fn discovery_normalizes_target_dot_segments_without_walking_outside_root() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("AGENTS.md"), "").unwrap();
    let disabled = BTreeSet::new();
    let target = root.path().join("absent/../file.rs");
    let files = find_rule_candidates(
        FinderOptions {
            project_root: Some(root.path()),
            target_file: Some(&target),
            home_dir: root.path(),
            disabled_sources: &disabled,
            skip_user_home: true,
        },
        &mut RuleDiscoveryCache::default(),
    );
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].distance, 0);
    assert_eq!(files[0].relative_path, "AGENTS.md");
}
