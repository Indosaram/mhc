use maho_ext_rules::{config::config_from_environment, rules::engine::Engine};
use std::fs;

#[test]
fn injected_discovery_and_content_drive_static_loading() {
    use maho_ext_rules::rules::{
        engine::EngineDeps,
        finder::{FinderOptions, RuleDiscoveryCache},
        types::RuleCandidate,
    };
    struct Fixture;
    impl EngineDeps for Fixture {
        fn find_project_root(&self, _: &std::path::Path) -> Option<std::path::PathBuf> {
            Some("/fixture".into())
        }
        fn find_candidates(
            &self,
            _: FinderOptions<'_>,
            _: &mut RuleDiscoveryCache,
        ) -> Vec<RuleCandidate> {
            vec![RuleCandidate {
                path: "/fixture/AGENTS.md".into(),
                real_path: "/fixture/AGENTS.md".into(),
                source: "AGENTS.md".into(),
                distance: 0,
                is_global: false,
                is_single_file: true,
                relative_path: "AGENTS.md".into(),
            }]
        }
        fn read_file(&self, _: &std::path::Path) -> Option<String> {
            Some("---\nalwaysApply: true\n---\nfixture".into())
        }
    }
    // Given
    let mut engine = Engine::with_deps(
        config_from_environment(|_| None),
        "/home".into(),
        Box::new(Fixture),
    );
    // When
    let loaded = engine.load_static_rules(std::path::Path::new("/fixture"));
    // Then
    assert_eq!(loaded.rules.len(), 1);
    assert_eq!(loaded.rules[0].candidate.source, "AGENTS.md");
    assert!(loaded.diagnostics.is_empty());
}

#[test]
fn static_root_single_file_uses_first_source() {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::write(root.path().join("Cargo.toml"), "").unwrap();
    fs::write(root.path().join("AGENTS.md"), "first").unwrap();
    fs::write(root.path().join("CLAUDE.md"), "second").unwrap();
    let mut engine = Engine::new(config_from_environment(|_| None), home.path().into());
    let loaded = engine.load_static_rules(root.path());
    assert_eq!(loaded.rules.len(), 1);
    assert_eq!(loaded.rules[0].candidate.source, "AGENTS.md");
}
#[test]
fn dynamic_targets_deduplicate_shared_rule() {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::write(root.path().join("Cargo.toml"), "").unwrap();
    fs::create_dir_all(root.path().join(".omo/rules")).unwrap();
    fs::write(
        root.path().join(".omo/rules/r.md"),
        "---\nglobs: '**/*.rs'\n---\nfixture",
    )
    .unwrap();
    for name in ["a.rs", "b.rs"] {
        fs::write(root.path().join(name), "").unwrap();
    }
    let mut engine = Engine::new(config_from_environment(|_| None), home.path().into());
    let loaded = engine
        .load_dynamic_rules(
            root.path(),
            &[root.path().join("a.rs"), root.path().join("b.rs")],
        )
        .unwrap();
    assert_eq!(loaded.rules.len(), 1);
}
#[test]
#[cfg(unix)]
fn project_rule_symlink_outside_root_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::write(root.path().join("Cargo.toml"), "").unwrap();
    fs::write(home.path().join("outside.md"), "fixture").unwrap();
    std::os::unix::fs::symlink(
        home.path().join("outside.md"),
        root.path().join("AGENTS.md"),
    )
    .unwrap();
    let mut engine = Engine::new(config_from_environment(|_| None), home.path().into());
    let loaded = engine.load_static_rules(root.path());
    assert!(loaded.rules.is_empty());
    assert_eq!(loaded.diagnostics.len(), 1);
}
#[test]
fn fingerprints_invalidate_on_rule_addition_and_reset() {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::write(root.path().join("Cargo.toml"), "").unwrap();
    let target = root.path().join("a.rs");
    fs::write(&target, "").unwrap();
    let mut engine = Engine::new(config_from_environment(|_| None), home.path().into());
    let first = engine.fingerprint_dynamic_targets(root.path(), &[target.clone(), target.clone()]);
    assert_eq!(first.len(), 1);
    assert!(!engine.is_dynamic_target_fingerprint_current(&first[0]));
    engine.commit_dynamic_target_fingerprints(&first);
    let unchanged = engine.fingerprint_dynamic_targets(root.path(), std::slice::from_ref(&target));
    assert!(engine.is_dynamic_target_fingerprint_current(&unchanged[0]));
    fs::write(root.path().join("AGENTS.md"), "new").unwrap();
    let changed = engine.fingerprint_dynamic_targets(root.path(), &[target]);
    assert_ne!(first[0].fingerprint, changed[0].fingerprint);
    assert!(!engine.is_dynamic_target_fingerprint_current(&changed[0]));
    engine.reset_session(None);
    assert!(!engine.is_dynamic_target_fingerprint_current(&first[0]));
}
#[test]
fn relative_paths_cross_siblings_and_normalize_dot_segments() {
    use maho_ext_rules::rules::engine::relative_path;
    use std::path::Path;
    assert_eq!(
        relative_path(
            Path::new("/tmp/project/left"),
            Path::new("/tmp/project/right/file.rs")
        ),
        "../right/file.rs"
    );
    assert_eq!(
        relative_path(
            Path::new("/tmp/project"),
            Path::new("/tmp/project/dir/../file.rs")
        ),
        "file.rs"
    );
    assert_eq!(
        relative_path(Path::new("/tmp/project"), Path::new("/tmp/project")),
        ""
    );
}

#[test]
fn dynamic_discovery_reaches_repository_level_instructions_from_a_workspace_member() {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    for (path, content) in [
        (".git/HEAD", "ref: refs/heads/main\n"),
        ("Cargo.toml", "[workspace]\n"),
        (
            ".github/instructions/rust.instructions.md",
            "---\napplyTo: \"crates/**/*.rs\"\n---\nREPO-RUST\n",
        ),
        ("crates/member/Cargo.toml", "[package]\n"),
        ("crates/member/src/lib.rs", "pub fn f() {}\n"),
    ] {
        let path = repo.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    let mut engine = Engine::new(config_from_environment(|_| None), home.path().into());
    let loaded = engine
        .load_dynamic_rules(&repo, &[repo.join("crates/member/src/lib.rs")])
        .unwrap();
    assert!(
        loaded
            .rules
            .iter()
            .any(|rule| rule.body.trim() == "REPO-RUST")
    );
}

#[test]
fn dynamic_discovery_selects_only_the_higher_priority_root_single_file() {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let project = root.path().join("proj");
    for (path, content) in [
        ("package.json", "{}\n"),
        ("AGENTS.md", "ROOT-AGENTS\n"),
        ("CLAUDE.md", "ROOT-CLAUDE\n"),
        ("src/deep/index.ts", "export {};\n"),
    ] {
        let path = project.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    let mut engine = Engine::new(config_from_environment(|_| None), home.path().into());
    let loaded = engine
        .load_dynamic_rules(&project, &[project.join("src/deep/index.ts")])
        .unwrap();
    let single: Vec<_> = loaded
        .rules
        .iter()
        .filter(|rule| rule.candidate.is_single_file)
        .map(|rule| rule.candidate.source.as_str())
        .collect();
    assert_eq!(single, ["AGENTS.md"]);
}
#[test]
fn relative_path_different_drives_returns_target_verbatim() {
    use maho_ext_rules::rules::engine::relative_path;
    use std::path::Path;
    assert_eq!(
        relative_path(Path::new("C:/a/b"), Path::new("D:/x/y")),
        "D:/x/y"
    );
}

/// The static load is kept between prompts while nothing it was read from changes.
mod static_memo {
    use super::*;
    use maho_ext_rules::rules::{
        engine::EngineDeps,
        finder::{FinderOptions, RuleDiscoveryCache, find_rule_candidates},
        types::RuleCandidate,
    };
    use std::{
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::SystemTime,
    };

    /// Real filesystem discovery that counts its scans and treats every path as long unchanged.
    struct CountingDeps(Arc<AtomicUsize>);
    impl EngineDeps for CountingDeps {
        fn find_candidates(
            &self,
            options: FinderOptions<'_>,
            cache: &mut RuleDiscoveryCache,
        ) -> Vec<RuleCandidate> {
            self.0.fetch_add(1, Ordering::SeqCst);
            find_rule_candidates(options, cache)
        }
        fn last_change(&self, _: &Path) -> Option<SystemTime> {
            None
        }
    }
    fn counting_engine(home: &Path) -> (Engine, Arc<AtomicUsize>) {
        let scans = Arc::new(AtomicUsize::new(0));
        let engine = Engine::with_deps(
            config_from_environment(|_| None),
            home.into(),
            Box::new(CountingDeps(Arc::clone(&scans))),
        );
        (engine, scans)
    }
    fn bodies(engine: &mut Engine, root: &Path) -> Vec<String> {
        engine
            .load_static_rules(root)
            .rules
            .into_iter()
            .map(|rule| rule.body)
            .collect()
    }
    fn sources(engine: &mut Engine, root: &Path) -> Vec<String> {
        engine
            .load_static_rules(root)
            .rules
            .into_iter()
            .map(|rule| rule.candidate.source)
            .collect()
    }

    #[test]
    fn static_load_is_reused_until_a_rule_file_changes() {
        // Given
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        fs::write(root.path().join("Cargo.toml"), "").unwrap();
        fs::create_dir_all(root.path().join(".omo/rules")).unwrap();
        let rule = root.path().join(".omo/rules/r.md");
        fs::write(&rule, "---\nalwaysApply: true\n---\nONE").unwrap();
        let (mut engine, scans) = counting_engine(home.path());
        // When nothing changes between two loads
        assert_eq!(bodies(&mut engine, root.path()), ["ONE"]);
        assert_eq!(bodies(&mut engine, root.path()), ["ONE"]);
        // Then the second one came from the first scan
        assert_eq!(scans.load(Ordering::SeqCst), 1);
        // When the rule is edited (to another length, so its stamp moves on any clock)
        fs::write(&rule, "---\nalwaysApply: true\n---\nTWO, LONGER").unwrap();
        // Then the next load scans again and the one after it is reused again
        assert_eq!(bodies(&mut engine, root.path()), ["TWO, LONGER"]);
        assert_eq!(bodies(&mut engine, root.path()), ["TWO, LONGER"]);
        assert_eq!(scans.load(Ordering::SeqCst), 2);
        // And a reload scans whatever the stamps say
        engine.reset_session(None);
        assert_eq!(bodies(&mut engine, root.path()), ["TWO, LONGER"]);
        assert_eq!(scans.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn static_load_notices_rule_files_that_appear_or_disappear() {
        // Given
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        fs::write(root.path().join("Cargo.toml"), "").unwrap();
        let (mut engine, scans) = counting_engine(home.path());
        assert!(sources(&mut engine, root.path()).is_empty());
        assert!(sources(&mut engine, root.path()).is_empty());
        assert_eq!(scans.load(Ordering::SeqCst), 1);
        // When a single file appears
        fs::write(root.path().join("AGENTS.md"), "single").unwrap();
        // Then it is loaded
        assert_eq!(sources(&mut engine, root.path()), ["AGENTS.md"]);
        // When a rule directory appears beside it
        fs::create_dir_all(root.path().join(".pi/rules")).unwrap();
        fs::write(
            root.path().join(".pi/rules/r.md"),
            "---\nalwaysApply: true\n---\nALWAYS",
        )
        .unwrap();
        // Then both are loaded
        assert_eq!(
            sources(&mut engine, root.path()),
            [".pi/rules", "AGENTS.md"]
        );
        // When the single file disappears
        fs::remove_file(root.path().join("AGENTS.md")).unwrap();
        // Then only the directory is left
        assert_eq!(sources(&mut engine, root.path()), [".pi/rules"]);
        assert_eq!(scans.load(Ordering::SeqCst), 4);
    }

    #[cfg(unix)]
    #[test]
    fn static_load_notices_a_rule_added_to_a_nested_rule_directory() {
        // Given
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        fs::write(root.path().join("Cargo.toml"), "").unwrap();
        let nested = root.path().join(".omo/rules/nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("a.md"), "---\nalwaysApply: true\n---\nA").unwrap();
        let (mut engine, scans) = counting_engine(home.path());
        assert_eq!(bodies(&mut engine, root.path()), ["A"]);
        // When a rule is added two levels below the rule directory
        fs::write(nested.join("b.md"), "---\nalwaysApply: true\n---\nB").unwrap();
        // (a later tick would move the directory's timestamps; move them instead of sleeping)
        fs::File::open(&nested)
            .unwrap()
            .set_modified(SystemTime::now() + std::time::Duration::from_secs(3600))
            .unwrap();
        // Then it is loaded
        assert_eq!(bodies(&mut engine, root.path()), ["A", "B"]);
        assert_eq!(scans.load(Ordering::SeqCst), 2);
    }
}
