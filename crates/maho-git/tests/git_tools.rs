//! The git tools against real temporary repositories.
use maho_git::{Git, tools};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?}");
}

fn repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    git(dir.path(), &["config", "user.email", "t@example.com"]);
    git(dir.path(), &["config", "user.name", "T"]);
    git(dir.path(), &["config", "commit.gpgsign", "false"]);
    std::fs::write(dir.path().join("a.rs"), "fn a() {}\nfn b() {}\n").expect("write");
    std::fs::write(dir.path().join("README.md"), "# x\n").expect("write");
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "feat(core): add a"]);
    git(
        dir.path(),
        &["commit", "-q", "--allow-empty", "-m", "fix: Handle b"],
    );
    dir
}

const CHILD_MARK: &str = "MAHO_GIT_TEST_CHILD";

/// Whether [`run_in_child`] started this process.
fn in_child() -> bool {
    std::env::var_os(CHILD_MARK).is_some()
}

/// Runs the test `name` alone in a child with the environment `change` makes, because a test must not
/// change its own, and checks that it passed.
fn run_in_child(name: &str, change: impl FnOnce(&mut Command)) {
    let mut command = Command::new(std::env::current_exe().expect("test binary"));
    command
        .args(["--exact", name, "--nocapture"])
        .env(CHILD_MARK, "1");
    change(&mut command);
    let output = command.output().expect("run the test again");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{name}:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn text(result: &maho_ext_api::ToolResult) -> String {
    serde_json::to_value(&result.content[0])
        .ok()
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default()
}

#[test]
fn overview_diff_hunk_and_commits() {
    let dir = repo();
    std::fs::write(dir.path().join("a.rs"), "fn a() { 1 }\nfn b() {}\n").expect("write");
    std::fs::write(dir.path().join("Cargo.lock"), "lock\n").expect("write");
    std::fs::write(dir.path().join("new.txt"), "n\n").expect("write");
    git(dir.path(), &["add", "a.rs", "Cargo.lock"]);

    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).expect("mkdir");
    let overview = tools::overview(&sub, &json!({})).expect("overview");
    let details = overview.details.clone().expect("details");
    assert_eq!(details["files"], json!(["a.rs"]));
    assert_eq!(details["excludedFiles"], json!(["Cargo.lock"]));
    assert_eq!(
        details["numstat"],
        json!([{"path": "a.rs", "additions": 1, "deletions": 1}])
    );
    assert!(
        details["stat"]
            .as_str()
            .unwrap_or_default()
            .contains("2 files changed")
    );
    let unstaged = tools::overview(
        dir.path(),
        &json!({"staged": false, "include_untracked": true}),
    )
    .expect("overview");
    assert_eq!(
        unstaged.details.expect("details")["untrackedFiles"],
        json!(["new.txt"])
    );

    let diff =
        tools::file_diff(dir.path(), &json!({"files": ["a.rs", "README.md"]})).expect("diff");
    let body = text(&diff);
    assert!(
        body.starts_with("=== a.rs ===\ndiff --git a/a.rs b/a.rs"),
        "{body}"
    );
    assert!(body.contains("+fn a() { 1 }"));
    assert!(!body.contains("README.md ==="));
    assert_eq!(
        text(&tools::file_diff(dir.path(), &json!({"files": ["README.md"]})).expect("diff")),
        "(no diff)"
    );
    assert!(tools::file_diff(dir.path(), &json!({"files": []})).is_err());

    let hunk = tools::hunk(dir.path(), &json!({"file": "a.rs", "hunks": [1]})).expect("hunk");
    assert!(text(&hunk).starts_with("@@ -1,2 +1,2 @@"));
    assert_eq!(
        text(&tools::hunk(dir.path(), &json!({"file": "a.rs", "hunks": [3]})).expect("hunk")),
        "(no matching hunks)"
    );

    let commits = tools::recent_commits(dir.path(), &json!({"count": 5})).expect("commits");
    let details = commits.details.expect("details");
    assert_eq!(
        details["commits"],
        json!(["fix: Handle b", "feat(core): add a"])
    );
    assert_eq!(details["stats"]["scopeUsagePercent"], json!(50));
    assert_eq!(details["stats"]["lowercaseSummaryPercent"], json!(50));
    assert_eq!(details["stats"]["topScopes"], json!({"core": 1}));
    assert_eq!(
        details["stats"]["commonVerbs"],
        json!({"add": 1, "handle": 1})
    );
}

#[test]
fn outside_a_repository() {
    let dir = tempfile::tempdir().expect("tempdir");
    let error = tools::overview(dir.path(), &json!({})).expect_err("not a repo");
    assert!(error.to_string().starts_with("not a git repository"));
    assert!(!Git::new(dir.path()).is_repository());
}

#[test]
fn a_missing_git_is_named() {
    let empty = tempfile::tempdir().expect("tempdir");
    if !in_child() {
        run_in_child("a_missing_git_is_named", |command| {
            command.env("PATH", empty.path());
        });
        return;
    }
    let error = tools::overview(empty.path(), &json!({})).expect_err("no git");
    assert_eq!(error.to_string(), "`git` is not on PATH");
}

#[test]
fn a_repository_of_another_user_shows_the_reason_of_git() {
    if !in_child() {
        let dir = repo();
        let config = tempfile::NamedTempFile::new().expect("config");
        run_in_child(
            "a_repository_of_another_user_shows_the_reason_of_git",
            |command| {
                command
                    .current_dir(dir.path())
                    // Git's own switch for its ownership tests.
                    .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")
                    // No `safe.directory` of this machine.
                    .env("GIT_CONFIG_GLOBAL", config.path())
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env_remove("GIT_CONFIG_COUNT")
                    .env_remove("GIT_CONFIG_PARAMETERS");
            },
        );
        return;
    }
    let error = tools::overview(Path::new("."), &json!({}))
        .expect_err("not trusted")
        .to_string();
    assert!(error.contains("dubious ownership"), "{error}");
    assert!(error.contains("safe.directory"), "{error}");
}

#[test]
fn git_works_on_its_folder_inside_a_hook_of_another_repository() {
    let scratch = tempfile::tempdir().expect("scratch");
    if !in_child() {
        let dir = repo();
        let decoy = scratch.path().join("decoy");
        run_in_child(
            "git_works_on_its_folder_inside_a_hook_of_another_repository",
            |command| {
                command
                    .current_dir(dir.path())
                    .env("GIT_DIR", &decoy)
                    .env("GIT_COMMON_DIR", &decoy)
                    .env("GIT_OBJECT_DIRECTORY", &decoy)
                    .env("GIT_AUTHOR_NAME", "Exported Name");
            },
        );
        assert!(!decoy.exists());
        return;
    }
    let repo = Git::new(".");
    let head = repo.head().expect("head");
    let tree = repo.snapshot_tree(scratch.path(), &[]).expect("snapshot");
    let commit = repo.commit_tree(&tree, &head, "m").expect("commit");
    assert_eq!(
        repo.line(&["log", "-1", "--format=%an", &commit])
            .expect("author"),
        "Exported Name"
    );
}

#[test]
fn a_korean_path_is_reported_and_found_however_it_is_written() {
    let dir = repo();
    let name = "문서/보고서 a.rs";
    let file = dir.path().join("문서").join("보고서 a.rs");
    std::fs::create_dir(dir.path().join("문서")).expect("mkdir");
    std::fs::write(&file, "fn a() {}\n").expect("write");
    git(dir.path(), &["add", "."]);

    let overview = tools::overview(dir.path(), &json!({})).expect("overview");
    assert_eq!(overview.details.expect("details")["files"], json!([name]));

    let mut spellings = vec![
        name.to_owned(),
        format!("./{name}"),
        file.to_str().expect("utf-8").to_owned(),
    ];
    if cfg!(windows) {
        spellings.push(name.replace('/', "\\"));
        let real = file.canonicalize().expect("verbatim path");
        spellings.push(real.to_str().expect("utf-8").to_owned());
    }
    // The staged change is still there when the file is not.
    std::fs::remove_dir_all(dir.path().join("문서")).expect("remove");
    for spelling in spellings {
        let hunk = tools::hunk(dir.path(), &json!({"file": spelling})).expect("hunk");
        assert!(
            text(&hunk).starts_with("@@ -0,0 +1 @@\n+fn a() {}"),
            "{spelling}: {}",
            text(&hunk)
        );
        assert_eq!(hunk.details.expect("details")["file"], json!(name));
        let diff = tools::file_diff(dir.path(), &json!({"files": [spelling]})).expect("diff");
        assert!(text(&diff).starts_with(&format!("=== {name} ===\n")));
    }
}

#[test]
fn a_path_outside_the_repository_is_an_error() {
    let dir = repo();
    let outside = tempfile::NamedTempFile::new().expect("file");
    let path = outside.path().to_str().expect("utf-8");
    let error = tools::hunk(dir.path(), &json!({"file": path})).expect_err("outside");
    assert!(error.to_string().contains("outside repository"), "{error}");
}

#[cfg(unix)]
#[test]
fn an_absolute_path_through_a_link_to_the_repository_is_found() {
    let dir = repo();
    let links = tempfile::tempdir().expect("tempdir");
    let link = links.path().join("link");
    std::os::unix::fs::symlink(dir.path(), &link).expect("symlink");
    std::fs::write(dir.path().join("a.rs"), "changed\n").expect("write");
    let hunk = tools::hunk(
        &link,
        &json!({"file": link.join("a.rs").to_str(), "staged": false}),
    )
    .expect("hunk");
    assert!(text(&hunk).contains("+changed"), "{}", text(&hunk));
}

#[test]
fn a_worktree_with_a_path_over_the_windows_limit_is_checked_out() {
    let dir = repo();
    let repo = Git::new(dir.path());
    let long = format!("{}/f.txt", ["d".repeat(50).as_str(); 6].join("/"));
    assert!(long.len() > 300);
    let blob = repo
        .run_with_input(&["hash-object", "-w", "--stdin"], Some(b"long\n"))
        .expect("blob");
    let entry = format!("100644,{},{long}", String::from_utf8_lossy(&blob).trim());
    repo.run(&["update-index", "--add", "--cacheinfo", &entry])
        .expect("index");
    let tree = repo.line(&["write-tree"]).expect("tree");
    let commit = repo.commit_tree(&tree, "HEAD", "long").expect("commit");

    let base = tempfile::tempdir().expect("tempdir");
    let target = base.path().join("wt");
    let path = target.to_str().expect("utf-8");
    repo.run(&["worktree", "add", "--detach", path, &commit])
        .expect("worktree");
    // Git for Windows may check it out with CRLF.
    let content = std::fs::read_to_string(target.join(&long)).expect("read");
    assert_eq!(content.trim_end(), "long");
    let changed = Git::new(&target).changed_files(false).expect("status");
    assert!(changed.is_empty(), "{changed:?}");
}

#[test]
fn unstaged_queries_neither_write_the_index_nor_name_touched_files() {
    let dir = repo();
    std::fs::write(dir.path().join("binary"), b"a\0b").expect("write");
    git(dir.path(), &["add", "binary"]);
    git(dir.path(), &["commit", "-q", "-m", "binary"]);
    for touched in ["README.md", "binary"] {
        std::fs::File::options()
            .write(true)
            .open(dir.path().join(touched))
            .expect("open")
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))
            .expect("touch");
    }
    std::fs::write(dir.path().join("a.rs"), "fn a() {}\n").expect("write");
    let index = || std::fs::read(dir.path().join(".git/index")).expect("index");
    let before = index();

    let overview = tools::overview(dir.path(), &json!({"staged": false})).expect("overview");
    let details = overview.details.expect("details");
    assert_eq!(details["files"], json!(["a.rs"]));
    assert_eq!(
        details["numstat"],
        json!([{"path": "a.rs", "additions": 0, "deletions": 1}])
    );
    for touched in ["README.md", "binary"] {
        let diff = tools::file_diff(dir.path(), &json!({"files": [touched], "staged": false}))
            .expect("diff");
        assert_eq!(text(&diff), "(no diff)");
    }
    let repo = Git::new(dir.path());
    let patch = repo.diff_patch(&[]).expect("patch");
    let patch = String::from_utf8(patch).expect("utf-8");
    assert_eq!(patch.matches("diff --git ").count(), 1, "{patch}");
    assert!(index() == before, "a query rewrote the index");

    // The same query without the setting does write it, so the files above were really touched.
    git(dir.path(), &["diff", "--stat"]);
    assert!(index() != before, "the files were not out of date");
}

#[test]
fn snapshot_and_patched_trees() {
    let dir = repo();
    let repo = Git::new(dir.path());
    let scratch = tempfile::tempdir().expect("scratch");
    let base = repo.snapshot_tree(scratch.path(), &[]).expect("snapshot");
    std::fs::write(dir.path().join("a.rs"), "changed\n").expect("write");
    std::fs::write(dir.path().join("untracked.txt"), "u\n").expect("write");
    let after = repo.snapshot_tree(scratch.path(), &[]).expect("snapshot");
    assert_ne!(base, after);
    // The real index is untouched.
    assert!(repo.changed_files(true).expect("cached").is_empty());
    let patch = repo.diff_trees(&base, &after).expect("diff");
    let patched = repo
        .patched_tree(&base, &patch, scratch.path())
        .expect("patched");
    assert_eq!(patched, after);
}

#[test]
fn a_snapshot_leaves_out_the_given_paths_literally() {
    let dir = repo();
    let repo = Git::new(dir.path());
    let scratch = tempfile::tempdir().expect("scratch");
    std::fs::write(dir.path().join(".gitignore"), "ignored/\n").expect("write");
    let base = repo.snapshot_tree(scratch.path(), &[]).expect("snapshot");
    for name in ["l[i]nk", "ignored", "sub"] {
        std::fs::create_dir_all(dir.path().join(name)).expect("mkdir");
        std::fs::write(dir.path().join(name).join("f.txt"), "f\n").expect("write");
    }
    std::fs::write(dir.path().join("link"), "a file\n").expect("write");
    let leave_out = ["l[i]nk", "ignored"].map(str::to_owned);
    let after = repo
        .snapshot_tree(scratch.path(), &leave_out)
        .expect("snapshot");
    let names = repo
        .text(&["diff", "--name-only", &base, &after])
        .expect("diff");
    assert_eq!(names, "link\nsub/f.txt\n");
}

#[test]
fn a_snapshot_accepts_paths_to_leave_out_inside_a_submodule() {
    let dir = repo();
    let dep = dir.path().join("dep");
    std::fs::create_dir_all(dep.join("link")).expect("mkdir");
    std::fs::write(dep.join("link/f.txt"), "f\n").expect("write");
    git(&dep, &["init", "-q"]);
    let repo = Git::new(dir.path());
    Git::new(&dep)
        .run_committing(&[
            "commit",
            "-q",
            "--no-gpg-sign",
            "--allow-empty",
            "-m",
            "dep",
        ])
        .expect("commit");
    git(dir.path(), &["add", "dep"]);
    git(dir.path(), &["commit", "-q", "-m", "submodule"]);
    let scratch = tempfile::tempdir().expect("scratch");
    let base = repo.snapshot_tree(scratch.path(), &[]).expect("snapshot");
    std::fs::create_dir(dir.path().join("link")).expect("mkdir");
    std::fs::write(dir.path().join("link/f.txt"), "f\n").expect("write");
    let leave_out = ["dep/link", "link"].map(str::to_owned);
    let after = repo
        .snapshot_tree(scratch.path(), &leave_out)
        .expect("snapshot");
    assert_eq!(base, after);
}
