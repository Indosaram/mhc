//! Given/when/then tests for the `.omo/evidence` retention sweep (omo #10799).

use filetime::FileTime;
use maho_config::{Env, LoadOptions, load};
use maho_ulw_session::evidence::{
    DEFAULT_RETENTION_DAYS, SweepResult, retention_days, sweep_expired_evidence,
};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const DAY: Duration = Duration::from_secs(86_400);

fn now() -> SystemTime {
    SystemTime::now()
}

fn age(path: &Path, days: u64) {
    let at = FileTime::from_system_time(now() - DAY * u32::try_from(days).expect("days"));
    filetime::set_file_mtime(path, at).expect("set mtime");
}

struct Repo {
    _dir: tempfile::TempDir,
    sandbox: PathBuf,
    root: PathBuf,
    evidence: PathBuf,
}

impl Repo {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let sandbox = dir.path().canonicalize().expect("canonical");
        let root = sandbox.join("repo");
        let evidence = root.join(".omo").join("evidence");
        std::fs::create_dir_all(&evidence).expect("mkdir");
        std::fs::write(evidence.join(".gitignore"), "*\n").expect("gitignore");
        Self {
            _dir: dir,
            sandbox,
            root,
            evidence,
        }
    }

    /// A folder under `.omo/evidence` holding `files` (name, age in days), itself `days` old.
    fn folder(&self, relative: &str, days: u64, files: &[(&str, u64)]) -> PathBuf {
        let dir = self.evidence.join(relative);
        std::fs::create_dir_all(&dir).expect("mkdir");
        for (name, file_days) in files {
            std::fs::write(dir.join(name), "evidence\n").expect("write");
            age(&dir.join(name), *file_days);
        }
        age(&dir, days);
        dir
    }

    fn sweep(&self, retention_days: u64) -> SweepResult {
        sweep_expired_evidence(&self.root, retention_days, now(), &[])
    }
}

#[test]
fn removes_a_folder_whose_newest_file_is_older_than_the_retention_period() {
    // Given a 40-day-old evidence folder.
    let repo = Repo::new();
    let old = repo.folder("20261001-old-change", 40, &[("log.txt", 40)]);

    // When the sweep runs with a 30-day retention.
    let result = repo.sweep(30);

    // Then the folder is gone, reported, and the ignore file stays.
    assert!(!old.exists());
    assert_eq!(result.removed, [".omo/evidence/20261001-old-change"]);
    assert!(result.failed.is_empty());
    assert!(repo.evidence.join(".gitignore").exists());
}

#[test]
fn keeps_a_recent_folder_and_an_old_folder_that_still_holds_one_recent_file() {
    // Given a recent folder and an old folder with one recent file.
    let repo = Repo::new();
    let recent = repo.folder("20261125-recent", 5, &[("log.txt", 5)]);
    let mixed = repo.folder("20261001-mixed", 40, &[("old.txt", 40), ("new.txt", 2)]);

    // When the sweep runs.
    let result = repo.sweep(30);

    // Then both stay.
    assert!(recent.exists());
    assert!(mixed.exists());
    assert_eq!(result, SweepResult::default());
}

#[test]
fn ages_each_ulw_loop_session_folder_on_its_own() {
    // Given a stale and a live ulw-loop session folder under the shared `ulw/` group.
    let repo = Repo::new();
    let stale = repo.folder("ulw/stale-session/G001/a1", 45, &[("log.txt", 45)]);
    age(&repo.evidence.join("ulw/stale-session/G001"), 45);
    age(&repo.evidence.join("ulw/stale-session"), 45);
    let live = repo.folder("ulw/live-session/G001/a1", 1, &[("log.txt", 1)]);

    // When the sweep runs.
    let result = repo.sweep(30);

    // Then only the stale session folder goes; the group folder stays.
    assert!(!repo.evidence.join("ulw/stale-session").exists());
    assert!(!stale.exists());
    assert!(live.exists());
    assert_eq!(result.removed, [".omo/evidence/ulw/stale-session"]);
}

#[test]
fn keeps_everything_when_retention_is_zero() {
    let repo = Repo::new();
    let ancient = repo.folder("20200101-ancient", 2000, &[("log.txt", 2000)]);

    let result = repo.sweep(0);

    assert!(ancient.exists());
    assert_eq!(result, SweepResult::default());
}

#[test]
fn never_sweeps_the_home_directory_or_a_directory_that_contains_it() {
    // Given an ancient folder in a repo that is the home directory, or that contains it.
    let repo = Repo::new();
    let ancient = repo.folder("20200101-ancient", 2000, &[("log.txt", 2000)]);

    // When the sweep runs with each home form.
    let as_home = sweep_expired_evidence(&repo.root, 30, now(), std::slice::from_ref(&repo.root));
    let above_home =
        sweep_expired_evidence(&repo.root, 30, now(), &[repo.root.join("users").join("me")]);

    // Then nothing is swept.
    assert!(ancient.exists());
    assert_eq!(as_home, SweepResult::default());
    assert_eq!(above_home, SweepResult::default());
}

#[test]
fn still_sweeps_a_project_that_lives_under_the_home_directory() {
    let repo = Repo::new();
    let old = repo.folder("20261001-old-change", 40, &[("log.txt", 40)]);

    let result = sweep_expired_evidence(&repo.root, 30, now(), std::slice::from_ref(&repo.sandbox));

    assert!(!old.exists());
    assert_eq!(result.removed, [".omo/evidence/20261001-old-change"]);
}

#[test]
fn does_nothing_in_a_project_without_omo_evidence() {
    let repo = Repo::new();
    std::fs::remove_dir_all(repo.root.join(".omo")).expect("rm");

    assert_eq!(repo.sweep(30), SweepResult::default());
}

#[cfg(unix)]
#[test]
fn never_follows_or_deletes_through_a_symlink_that_points_outside_the_evidence_root() {
    use std::os::unix::fs::symlink;

    // Given an ancient folder outside the project, linked at the top of the evidence root and
    // from inside an expired folder.
    let repo = Repo::new();
    let outside = repo.sandbox.join("outside");
    std::fs::create_dir(&outside).expect("mkdir");
    std::fs::write(outside.join("precious.txt"), "keep me\n").expect("write");
    age(&outside.join("precious.txt"), 400);
    age(&outside, 400);
    let top_link = repo.evidence.join("linked-out");
    symlink(&outside, &top_link).expect("top link");
    let holder = repo.folder("20260901-holder", 90, &[]);
    let inner_link = holder.join("out");
    symlink(&outside, &inner_link).expect("inner link");
    let at = FileTime::from_system_time(now() - DAY * 90);
    filetime::set_symlink_file_times(&inner_link, at, at).expect("link time");
    age(&holder, 90);

    // When the sweep runs.
    let result = repo.sweep(30);

    // Then the expired holder goes, as a link-holding folder, and nothing outside is touched.
    assert!(outside.join("precious.txt").exists());
    assert!(top_link.symlink_metadata().is_ok());
    assert!(!holder.exists());
    assert_eq!(result.removed, [".omo/evidence/20260901-holder"]);
}

#[cfg(unix)]
#[test]
fn leaves_everything_alone_when_omo_evidence_itself_is_a_symlink() {
    use std::os::unix::fs::symlink;

    // Given `.omo/evidence` linked to a folder holding ancient data.
    let repo = Repo::new();
    let outside = repo.sandbox.join("elsewhere");
    let foreign = outside.join("20260101-foreign");
    std::fs::create_dir_all(&foreign).expect("mkdir");
    std::fs::write(foreign.join("data.txt"), "x\n").expect("write");
    age(&foreign.join("data.txt"), 300);
    age(&foreign, 300);
    std::fs::remove_dir_all(&repo.evidence).expect("rm");
    symlink(&outside, &repo.evidence).expect("link");

    // When the sweep runs.
    let result = repo.sweep(30);

    // Then nothing is swept.
    assert!(foreign.join("data.txt").exists());
    assert_eq!(result, SweepResult::default());
}

#[cfg(unix)]
#[test]
fn recognizes_the_home_directory_through_a_symlinked_path_form() {
    use std::os::unix::fs::symlink;

    let repo = Repo::new();
    let ancient = repo.folder("20200101-ancient", 2000, &[("log.txt", 2000)]);
    let linked_home = repo.sandbox.join("linked-home");
    symlink(&repo.root, &linked_home).expect("link");

    let via_link =
        sweep_expired_evidence(&linked_home, 30, now(), std::slice::from_ref(&repo.root));
    let to_link = sweep_expired_evidence(&repo.root, 30, now(), &[linked_home]);

    assert!(ancient.exists());
    assert_eq!(via_link, SweepResult::default());
    assert_eq!(to_link, SweepResult::default());
}

fn load_project(config: Option<&str>) -> maho_config::LoadResult {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().canonicalize().expect("canonical");
    let project = home.join("project");
    std::fs::create_dir_all(project.join(".omo")).expect("mkdir");
    if let Some(text) = config {
        std::fs::write(project.join(".omo/omo.jsonc"), text).expect("config");
    }
    let mut env = Env::new();
    env.insert("HOME".into(), home.to_string_lossy().into_owned());
    load(
        &LoadOptions::new(project.clone())
            .with_env(env)
            .with_account_home(Some(home.clone())),
    )
}

#[test]
fn retention_days_defaults_to_thirty_and_reads_the_evidence_section() {
    assert_eq!(
        retention_days(&load_project(None)),
        Ok(DEFAULT_RETENTION_DAYS)
    );
    assert_eq!(
        retention_days(&load_project(Some(
            r#"{"evidence": {"retention_days": 7}}"#
        ))),
        Ok(7)
    );
}

#[test]
fn retention_days_refuses_a_config_that_did_not_load_instead_of_using_the_default() {
    let loaded = load_project(Some(r#"{"evidence": {"retention_days": 7"#));

    assert!(retention_days(&loaded).is_err());
}
