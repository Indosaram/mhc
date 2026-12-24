//! The isolation lifecycle against real temporary git repositories and plain directories.
use maho_isolation::{BackendChoice, IsolationSettings, MergeMode, TaskIsolation};
use maho_task::isolation::WorkspaceIsolation;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    git(dir.path(), &["config", "user.email", "t@example.com"]);
    git(dir.path(), &["config", "user.name", "T"]);
    git(dir.path(), &["config", "commit.gpgsign", "false"]);
    git(dir.path(), &["config", "core.autocrlf", "false"]);
    git(dir.path(), &["config", "core.eol", "lf"]);
    std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").expect("write");
    std::fs::write(dir.path().join(".gitignore"), "target/\n").expect("write");
    std::fs::create_dir(dir.path().join("sub")).expect("mkdir");
    std::fs::write(dir.path().join("sub/b.txt"), "b\n").expect("write");
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "init"]);
    dir
}

fn backend(root: &Path, settings: IsolationSettings) -> TaskIsolation {
    TaskIsolation::with_settings(root, Arc::new(move |_| settings.clone()))
}

/// Path and text of the patch a note names last.
fn patch_of(note: &str) -> (String, String) {
    let path = note.rsplit("Patch: ").next().expect("path").trim();
    let text = std::fs::read_to_string(path).expect("patch");
    (path.to_owned(), text)
}

fn worktrees(dir: &Path) -> usize {
    git(dir, &["worktree", "list", "--porcelain"])
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn worktree_mirrors_live_state_and_patch_applies_back() {
    let repo = repo();
    let wt = tempfile::tempdir().expect("wt");
    // Parent WIP: staged, unstaged and untracked (and an ignored file that is not carried).
    std::fs::write(repo.path().join("a.txt"), "one\ntwo\nstaged\n").expect("write");
    git(repo.path(), &["add", "a.txt"]);
    std::fs::write(repo.path().join("sub/b.txt"), "b\nunstaged\n").expect("write");
    std::fs::write(repo.path().join("new.txt"), "untracked\n").expect("write");
    std::fs::create_dir(repo.path().join("target")).expect("mkdir");
    std::fs::write(repo.path().join("target/out"), "ignored\n").expect("write");

    let iso = backend(wt.path(), IsolationSettings::default());
    let ws = iso
        .prepare("Fix1", &repo.path().join("sub"))
        .await
        .expect("prepare");
    assert!(ws.cwd.ends_with("m/sub"), "{}", ws.cwd.display());
    let merged = ws.cwd.parent().expect("m").to_path_buf();
    assert_eq!(
        std::fs::read_to_string(merged.join("a.txt")).expect("read"),
        "one\ntwo\nstaged\n"
    );
    assert_eq!(
        std::fs::read_to_string(merged.join("sub/b.txt")).expect("read"),
        "b\nunstaged\n"
    );
    assert_eq!(
        std::fs::read_to_string(merged.join("new.txt")).expect("read"),
        "untracked\n"
    );
    assert!(!merged.join("target/out").exists());
    assert_eq!(git(&merged, &["diff", "--cached", "--name-only"]), "a.txt");
    assert_eq!(worktrees(repo.path()), 2);

    // The child edits, adds, deletes and even commits inside the isolation.
    std::fs::write(ws.cwd.join("b.txt"), "b\nunstaged\nchild\n").expect("write");
    std::fs::write(merged.join("added.txt"), "added\n").expect("write");
    std::fs::remove_file(merged.join("new.txt")).expect("rm");
    git(&merged, &["add", "-A"]);
    git(&merged, &["commit", "-q", "-m", "child commit"]);
    std::fs::write(merged.join("later.txt"), "after commit\n").expect("write");

    // The parent moves on meanwhile; that drift is not the task's work.
    std::fs::write(repo.path().join("unrelated.txt"), "parent\n").expect("write");

    let note = iso.finish(&ws, true).await.expect("finish").expect("note");
    assert!(
        note.starts_with("Isolation (worktree): applied 4 changed files"),
        "{note}"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("sub/b.txt")).expect("read"),
        "b\nunstaged\nchild\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("added.txt")).expect("read"),
        "added\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("later.txt")).expect("read"),
        "after commit\n"
    );
    assert!(!repo.path().join("new.txt").exists());
    assert!(repo.path().join("unrelated.txt").exists());
    // Parent HEAD and index unchanged; the isolation is gone and unregistered.
    assert_eq!(git(repo.path(), &["log", "--format=%s"]), "init");
    assert_eq!(
        git(repo.path(), &["diff", "--cached", "--name-only"]),
        "a.txt"
    );
    assert!(!merged.exists());
    assert_eq!(worktrees(repo.path()), 1);
    let patches: Vec<_> = std::fs::read_dir(wt.path().join("patches"))
        .expect("patches")
        .collect();
    assert_eq!(patches.len(), 1);
}

/// Settings that change what a plain `git diff` prints neither lose the parent's changes on the way
/// in nor the child's on the way back.
#[tokio::test(flavor = "multi_thread")]
async fn the_users_diff_settings_do_not_reach_the_patches() {
    for (key, value) in [
        ("diff.noprefix", "true"),
        ("diff.context", "0"),
        ("diff.external", "echo"),
        ("diff.conv.textconv", "git hash-object"),
        ("diff.submodule", "log"),
    ] {
        let repo = repo();
        let wt = tempfile::tempdir().expect("wt");
        // A submodule entry without a checkout, moved to another commit in the index.
        let point_submodule_at_head = || {
            let entry = format!("160000,{},dep", git(repo.path(), &["rev-parse", "HEAD"]));
            git(
                repo.path(),
                &["update-index", "--add", "--cacheinfo", &entry],
            );
        };
        std::fs::create_dir(repo.path().join("dep")).expect("mkdir");
        point_submodule_at_head();
        git(repo.path(), &["commit", "-q", "-m", "submodule"]);
        point_submodule_at_head();
        std::fs::write(repo.path().join("a.txt"), "one\ntwo\nstaged\n").expect("write");
        git(repo.path(), &["add", "a.txt"]);
        std::fs::write(repo.path().join("sub/b.txt"), "b\nunstaged\n").expect("write");
        let info = repo.path().join(".git/info");
        std::fs::create_dir_all(&info).expect("mkdir");
        std::fs::write(info.join("attributes"), "*.txt diff=conv\n").expect("write");
        git(repo.path(), &["config", key, value]);

        let iso = backend(wt.path(), IsolationSettings::default());
        let ws = iso
            .prepare("Config", repo.path())
            .await
            .unwrap_or_else(|error| panic!("{key}: {error}"));
        let read = |path: std::path::PathBuf| std::fs::read_to_string(path).expect("read");
        assert_eq!(read(ws.cwd.join("a.txt")), "one\ntwo\nstaged\n", "{key}");
        assert_eq!(read(ws.cwd.join("sub/b.txt")), "b\nunstaged\n", "{key}");
        let index = ["ls-files", "--stage"];
        assert_eq!(git(&ws.cwd, &index), git(repo.path(), &index), "{key}");

        std::fs::write(ws.cwd.join("a.txt"), "one\nchild\nstaged\n").expect("write");
        let note = iso.finish(&ws, true).await.expect("finish").expect("note");
        assert!(note.contains("applied 1 changed file "), "{key}: {note}");
        assert_eq!(
            read(repo.path().join("a.txt")),
            "one\nchild\nstaged\n",
            "{key}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn failure_keeps_a_patch_and_no_changes_is_reported() {
    let repo = repo();
    let wt = tempfile::tempdir().expect("wt");
    let iso = backend(wt.path(), IsolationSettings::default());
    let ws = iso.prepare("Fail", repo.path()).await.expect("prepare");
    std::fs::write(ws.cwd.join("a.txt"), "half done\n").expect("write");
    let note = iso.finish(&ws, false).await.expect("finish").expect("note");
    assert!(
        note.contains("did not succeed; 1 file changed; not applied"),
        "{note}"
    );
    let first = patch_of(&note);
    assert!(first.1.contains("+half done"), "{}", first.1);
    assert_eq!(
        std::fs::read_to_string(repo.path().join("a.txt")).expect("read"),
        "one\ntwo\n"
    );
    assert!(!ws.cwd.exists());

    // The same task resumed: its new patch does not replace the first one.
    let ws = iso.prepare("Fail", repo.path()).await.expect("prepare");
    std::fs::write(ws.cwd.join("a.txt"), "second try\n").expect("write");
    let note = iso.finish(&ws, false).await.expect("finish").expect("note");
    let second = patch_of(&note);
    assert!(second.1.contains("+second try"), "{}", second.1);
    assert_ne!(first.0, second.0);
    assert_eq!(
        std::fs::read_to_string(&first.0).expect("first patch"),
        first.1
    );

    let ws = iso.prepare("Quiet", repo.path()).await.expect("prepare");
    let note = iso.finish(&ws, true).await.expect("finish").expect("note");
    assert!(note.ends_with("no changes."), "{note}");
    assert_eq!(worktrees(repo.path()), 1);
    assert!(iso.finish(&ws, true).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn keep_conflict_and_already_present() {
    let repo = repo();
    let wt = tempfile::tempdir().expect("wt");
    let keep = backend(
        wt.path(),
        IsolationSettings {
            apply: false,
            ..IsolationSettings::default()
        },
    );
    let ws = keep.prepare("Keep", repo.path()).await.expect("prepare");
    std::fs::write(ws.cwd.join("a.txt"), "one\nTWO\n").expect("write");
    let note = keep.finish(&ws, true).await.expect("finish").expect("note");
    assert!(note.contains("1 file changed; not applied"), "{note}");
    let patch_path = note.rsplit("Patch: ").next().expect("path").trim();
    let patch = std::fs::read_to_string(patch_path).expect("patch");
    assert!(patch.contains("-two\n+TWO"));
    assert_eq!(
        std::fs::read_to_string(repo.path().join("a.txt")).expect("read"),
        "one\ntwo\n"
    );

    // Same change already made in the parent: nothing to apply.
    let apply = backend(wt.path(), IsolationSettings::default());
    let ws = apply.prepare("Same", repo.path()).await.expect("prepare");
    std::fs::write(ws.cwd.join("a.txt"), "one\nTWO\n").expect("write");
    std::fs::write(repo.path().join("a.txt"), "one\nTWO\n").expect("write");
    let note = apply
        .finish(&ws, true)
        .await
        .expect("finish")
        .expect("note");
    assert!(note.contains("already present"), "{note}");

    // A conflicting parent edit: not applied, patch kept.
    let ws = apply.prepare("Clash", repo.path()).await.expect("prepare");
    std::fs::write(ws.cwd.join("a.txt"), "one\nchild\n").expect("write");
    std::fs::write(repo.path().join("a.txt"), "one\nparent\n").expect("write");
    let note = apply
        .finish(&ws, true)
        .await
        .expect("finish")
        .expect("note");
    assert!(note.contains("do not apply cleanly"), "{note}");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("a.txt")).expect("read"),
        "one\nparent\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn branch_mode_commits_and_cherry_picks() {
    let repo = repo();
    let wt = tempfile::tempdir().expect("wt");
    let iso = backend(
        wt.path(),
        IsolationSettings {
            merge: MergeMode::Branch,
            ..IsolationSettings::default()
        },
    );
    let ws = iso.prepare("Feature", repo.path()).await.expect("prepare");
    std::fs::write(ws.cwd.join("feature.txt"), "f\n").expect("write");
    let note = iso.finish(&ws, true).await.expect("finish").expect("note");
    assert!(note.contains("cherry-picked"), "{note}");
    assert_eq!(
        git(repo.path(), &["log", "-1", "--format=%s"]),
        "Changes from isolated task Feature"
    );
    assert_eq!(
        git(repo.path(), &["show", "--name-only", "--format=", "HEAD"]),
        "feature.txt"
    );
    assert_eq!(git(repo.path(), &["branch", "--list", "mhc/task/*"]), "");

    // apply off: the branch stays, the parent does not move.
    let keep = backend(
        wt.path(),
        IsolationSettings {
            merge: MergeMode::Branch,
            apply: false,
            ..IsolationSettings::default()
        },
    );
    let ws = keep.prepare("Later", repo.path()).await.expect("prepare");
    std::fs::write(ws.cwd.join("later.txt"), "l\n").expect("write");
    let note = keep.finish(&ws, true).await.expect("finish").expect("note");
    assert!(note.contains("branch `mhc/task/Later`"), "{note}");
    assert_eq!(
        git(
            repo.path(),
            &["show", "--name-only", "--format=", "mhc/task/Later"]
        ),
        "later.txt"
    );
    assert!(!repo.path().join("later.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_directory_copy_and_write_back() {
    let src = tempfile::tempdir().expect("src");
    let wt = tempfile::tempdir().expect("wt");
    std::fs::write(src.path().join("keep.txt"), "k\n").expect("write");
    std::fs::write(src.path().join("edit.txt"), "old\n").expect("write");
    std::fs::write(src.path().join("gone.txt"), "g\n").expect("write");
    let iso = backend(wt.path(), IsolationSettings::default());
    let ws = iso.prepare("Plain", src.path()).await.expect("prepare");
    std::fs::write(ws.cwd.join("edit.txt"), "new\n").expect("write");
    std::fs::write(ws.cwd.join("made.txt"), "m\n").expect("write");
    std::fs::remove_file(ws.cwd.join("gone.txt")).expect("rm");
    let note = iso.finish(&ws, true).await.expect("finish").expect("note");
    assert!(
        note.starts_with("Isolation (copy): applied 3 changed files"),
        "{note}"
    );
    assert_eq!(
        std::fs::read_to_string(src.path().join("edit.txt")).expect("read"),
        "new\n"
    );
    assert_eq!(
        std::fs::read_to_string(src.path().join("made.txt")).expect("read"),
        "m\n"
    );
    assert!(!src.path().join("gone.txt").exists());
    assert!(!ws.cwd.exists());

    // A parent edit made meanwhile blocks the write-back and keeps the copy.
    let ws = iso.prepare("Plain2", src.path()).await.expect("prepare");
    std::fs::write(ws.cwd.join("keep.txt"), "child\n").expect("write");
    std::fs::write(src.path().join("keep.txt"), "parent edit\n").expect("write");
    let note = iso.finish(&ws, true).await.expect("finish").expect("note");
    assert!(note.contains("changed meanwhile (keep.txt)"), "{note}");
    assert!(note.contains(".retained-"), "{note}");
    assert_eq!(
        std::fs::read_to_string(src.path().join("keep.txt")).expect("read"),
        "parent edit\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_plain_task_keeps_the_copy_only_when_the_patch_is_incomplete() {
    let src = tempfile::tempdir().expect("src");
    let wt = tempfile::tempdir().expect("wt");
    std::fs::write(src.path().join("edit.txt"), "old\n").expect("write");
    let iso = backend(wt.path(), IsolationSettings::default());

    let ws = iso.prepare("Text", src.path()).await.expect("prepare");
    std::fs::write(ws.cwd.join("edit.txt"), "new\n").expect("write");
    let note = iso.finish(&ws, false).await.expect("finish").expect("note");
    assert!(patch_of(&note).1.contains("-old\n+new"), "{note}");
    assert!(!note.contains(".retained-"), "{note}");

    let ws = iso.prepare("Binary", src.path()).await.expect("prepare");
    std::fs::write(ws.cwd.join("made.bin"), b"\0\x01result").expect("write");
    let note = iso.finish(&ws, false).await.expect("finish").expect("note");
    let kept = note
        .rsplit("kept at ")
        .next()
        .expect("path")
        .trim_end_matches('.');
    assert_eq!(
        std::fs::read(Path::new(kept).join("made.bin")).expect("kept file"),
        b"\0\x01result"
    );
    assert_eq!(
        std::fs::read_to_string(src.path().join("edit.txt")).expect("read"),
        "old\n"
    );
    assert!(!src.path().join("made.bin").exists());
}

/// A copy brings the parent's `target` along; a binary Cargo built there has the parent's path
/// compiled in and must not be taken as fresh in the copy.
#[tokio::test(flavor = "multi_thread")]
async fn cargo_rebuilds_a_crate_copied_with_its_target_directory() {
    fn cargo_run(dir: &Path) -> std::path::PathBuf {
        let out = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .args(["run", "--quiet", "--offline"])
            .current_dir(dir)
            .env("CARGO_TARGET_DIR", "target")
            .env("RUSTC_WRAPPER", "")
            .env("RUSTC_WORKSPACE_WRAPPER", "")
            .output()
            .expect("cargo");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let printed = String::from_utf8(out.stdout).expect("utf-8");
        std::fs::canonicalize(printed.trim()).expect("printed directory")
    }
    let src = tempfile::tempdir().expect("src");
    let wt = tempfile::tempdir().expect("wt");
    std::fs::create_dir(src.path().join("src")).expect("mkdir");
    std::fs::write(
        src.path().join("Cargo.toml"),
        "[package]\nname = \"where-am-i\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[workspace]\n",
    )
    .expect("write");
    let main = "fn main() { println!(\"{}\", env!(\"CARGO_MANIFEST_DIR\")); }\n";
    std::fs::write(src.path().join("src/main.rs"), main).expect("write");
    let real = |dir: &Path| std::fs::canonicalize(dir).expect("canonical");
    assert_eq!(cargo_run(src.path()), real(src.path()));

    let iso = backend(wt.path(), IsolationSettings::default());
    let ws = iso.prepare("Cargo", src.path()).await.expect("prepare");
    assert!(ws.cwd.join("target").is_dir());
    assert_eq!(cargo_run(&ws.cwd), real(&ws.cwd));

    // The refreshed times are neither the child's work nor a change of the parent's.
    let ws = iso.prepare("Edit", src.path()).await.expect("prepare");
    let edited = format!("// child\n{main}");
    std::fs::write(ws.cwd.join("src/main.rs"), &edited).expect("write");
    let note = iso.finish(&ws, true).await.expect("finish").expect("note");
    assert!(note.contains("applied 1 changed file "), "{note}");
    assert_eq!(
        std::fs::read_to_string(src.path().join("src/main.rs")).expect("read"),
        edited
    );
}

/// A socket cannot be copied and a fifo would block the copy; neither is the task's concern.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sockets_and_fifos_are_left_out_of_a_copy() {
    let src = tempfile::tempdir().expect("src");
    let wt = tempfile::tempdir().expect("wt");
    std::fs::write(src.path().join("a.txt"), "a\n").expect("write");
    let _listener =
        std::os::unix::net::UnixListener::bind(src.path().join("live.sock")).expect("bind");
    let fifo = Command::new("mkfifo")
        .arg(src.path().join("pipe"))
        .status()
        .expect("mkfifo");
    assert!(fifo.success());
    let iso = backend(wt.path(), IsolationSettings::default());
    let ws = iso.prepare("Sock", src.path()).await.expect("prepare");
    assert!(!ws.cwd.join("live.sock").exists() && !ws.cwd.join("pipe").exists());
    // A socket the child leaves behind does not stop the write-back either.
    let _child = std::os::unix::net::UnixListener::bind(ws.cwd.join("child.sock")).expect("bind");
    std::fs::write(ws.cwd.join("a.txt"), "b\n").expect("write");
    let note = iso.finish(&ws, true).await.expect("finish").expect("note");
    assert!(note.contains("applied 1 changed file "), "{note}");
    assert!(src.path().join("live.sock").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn copy_backend_on_git_and_fallback_note_and_refusals() {
    let repo = repo();
    let wt = tempfile::tempdir().expect("wt");
    let copy = backend(
        wt.path(),
        IsolationSettings {
            backend: BackendChoice::Copy,
            ..IsolationSettings::default()
        },
    );
    let ws = copy.prepare("Copy", repo.path()).await.expect("prepare");
    assert!(ws.cwd.join(".git").is_dir());
    std::fs::write(ws.cwd.join("a.txt"), "one\ntwo\nthree\n").expect("write");
    let note = copy.finish(&ws, true).await.expect("finish").expect("note");
    assert!(
        note.starts_with("Isolation (copy): applied 1 changed file"),
        "{note}"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("a.txt")).expect("read"),
        "one\ntwo\nthree\n"
    );
    assert_eq!(worktrees(repo.path()), 1);

    let cow = backend(
        wt.path(),
        IsolationSettings {
            backend: BackendChoice::Unsupported("btrfs".into()),
            ..IsolationSettings::default()
        },
    );
    let ws = cow.prepare("Cow", repo.path()).await.expect("prepare");
    let note = cow.finish(&ws, true).await.expect("finish").expect("note");
    assert!(
        note.starts_with("Isolation (worktree), fell back: backend `btrfs` is not available"),
        "{note}"
    );

    // The isolation root may not live inside the workspace.
    let inside = backend(&repo.path().join(".wt"), IsolationSettings::default());
    let error = inside.prepare("In", repo.path()).await.expect_err("inside");
    assert!(error.contains("inside"), "{error}");
}
