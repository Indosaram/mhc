use crate::common::Workspace;
use maho_ulw_loop::evidence_ignore::ensure_evidence_ignored;

#[test]
fn the_first_plan_write_makes_the_evidence_directory_ignore_itself() {
    // Given a fresh repository.
    let ws = Workspace::new();
    // When the first plan is written.
    ws.ok(&["create-goals", "--brief", "- add cache"]);
    // Then `.omo/evidence/.gitignore` ignores everything in that directory.
    assert_eq!(ws.read(".omo/evidence/.gitignore"), "*\n");
}

#[test]
fn a_custom_evidence_gitignore_is_kept_byte_for_byte() {
    // Given a user-written evidence ignore file.
    let ws = Workspace::new();
    let custom = "# user rules\r\n*.log\r\n!important.log";
    ws.write(".omo/evidence/.gitignore", custom);
    // When a plan is written.
    ws.ok(&["create-goals", "--brief", "- add cache"]);
    // Then the file is untouched.
    assert_eq!(ws.read(".omo/evidence/.gitignore"), custom);
}

#[test]
fn a_file_at_the_evidence_path_is_reported_and_left_alone_while_the_plan_still_saves() {
    // Given a regular file where `.omo/evidence` would be.
    let ws = Workspace::new();
    ws.write(".omo/evidence", "user data\n");
    // When a plan is written, and the setup is tried directly.
    ws.ok(&["create-goals", "--brief", "- add cache"]);
    let direct = ensure_evidence_ignored(ws.path());
    // Then the plan saved, the file is unchanged, and the setup reports the problem.
    assert!(ws.path().join(".omo/ulw-loop").is_dir());
    assert_eq!(ws.read(".omo/evidence"), "user data\n");
    assert!(direct.is_err());
}

#[cfg(unix)]
#[test]
fn a_symlinked_evidence_directory_is_never_written_through() {
    // Given `.omo/evidence` linked to a directory outside the repository.
    let ws = Workspace::new();
    let outside = tempfile::tempdir().expect("outside");
    std::fs::create_dir_all(ws.path().join(".omo")).expect("mkdir");
    std::os::unix::fs::symlink(outside.path(), ws.path().join(".omo/evidence")).expect("link");
    // When a plan is written.
    ws.ok(&["create-goals", "--brief", "- add cache"]);
    // Then nothing was created behind the link.
    assert_eq!(std::fs::read_dir(outside.path()).expect("read").count(), 0);
    assert!(ensure_evidence_ignored(ws.path()).is_err());
}
