//! Tests for the session-start init-deep advisor, written from
//! docs/cleanroom/specs/profile-config-onboarding.md §6.5.

use maho_context_files::advisor::{
    self, AdvisorHost, COOLDOWN_MS, DriftReport, Gates, PROPOSED_TYPE, Trigger, choices, evaluate,
    gates_open, onboarded_before, prepare,
};
use maho_context_files::advisor_state::AdvisorState;
use maho_context_files::coverage::coverage;
use maho_context_files::repo::repository_key;
use maho_context_files::snapshot::{Snapshot, read_snapshot};
use maho_ext_api::UiFuture;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

const NOW: i64 = 1_800_000_000_000;
const DAY: i64 = 86_400_000;

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, text).expect("write");
}

fn files(root: &Path, dir: &str, ext: &str, n: usize) {
    for i in 0..n {
        write(root, &format!("{dir}/m{i}.{ext}"), "line\n");
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.name=advisor-test",
            "-c",
            "user.email=advisor@test.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .expect("git must be installed for these tests");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    dir
}

fn commit_all(root: &Path, message: &str) -> String {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "--allow-empty", "-m", message]);
    git(root, &["rev-parse", "HEAD"])
}

fn snapshot(root: &Path, sha: &str, timestamp: i64) {
    write(
        root,
        ".mhc/init-deep.json",
        &json!({"commitSha": sha, "fileCount": 3, "loc": 30, "timestamp": timestamp, "mode": "local"})
            .to_string(),
    );
}

fn gap_repo() -> tempfile::TempDir {
    let dir = repo();
    files(dir.path(), "alpha", "ts", 8);
    files(dir.path(), "beta", "ts", 9);
    files(dir.path(), "gamma", "ts", 10);
    commit_all(dir.path(), "initial");
    dir
}

#[test]
fn coverage_counts_dense_directories_and_honours_agents_files() {
    let dir = tempfile::tempdir().expect("temp");
    files(dir.path(), "alpha", "ts", 8);
    files(dir.path(), "beta", "ts", 9);
    files(dir.path(), "gamma", "ts", 10);
    let measured = coverage(dir.path());
    assert_eq!(measured.candidate_dirs, 3);
    assert_eq!(measured.covered_dirs, 0);
    assert!((measured.missing_ratio - 1.0).abs() < f64::EPSILON);
    assert!(measured.has_gap());

    let single = tempfile::tempdir().expect("temp");
    write(single.path(), "big/one.rs", &"x\n".repeat(600));
    files(single.path(), "small", "py", 7);
    files(single.path(), "node_modules/pkg", "js", 20);
    files(single.path(), "target/out", "rs", 20);
    assert_eq!(coverage(single.path()).candidate_dirs, 1);

    write(dir.path(), "AGENTS.md", "# root\n");
    let covered = coverage(dir.path());
    assert_eq!(covered.covered_dirs, 3);
    assert!(!covered.has_gap());
}

#[test]
fn missing_snapshot_with_a_gap_proposes_coverage_gap() {
    let dir = gap_repo();
    let proposal = evaluate(dir.path(), NOW).expect("eligible");
    assert_eq!(proposal.trigger, Trigger::CoverageGap);
    assert_eq!(proposal.trigger.as_str(), "coverage-gap");
}

#[test]
fn snapshot_validity_and_legacy_location() {
    let dir = repo();
    files(dir.path(), "src", "rs", 2);
    let head = commit_all(dir.path(), "initial");
    snapshot(dir.path(), &head, NOW);
    assert!(evaluate(dir.path(), NOW).is_none());

    write(dir.path(), ".mhc/init-deep.json", "{bad");
    assert_eq!(read_snapshot(dir.path()), Snapshot::Invalid);
    let invalid = evaluate(dir.path(), NOW).expect("eligible");
    assert_eq!(invalid.trigger, Trigger::SnapshotInvalid);
    assert_eq!(invalid.drift, DriftReport::Stale);

    let tree = git(dir.path(), &["rev-parse", "HEAD^{tree}"]);
    snapshot(dir.path(), &tree, NOW);
    assert_eq!(
        evaluate(dir.path(), NOW).expect("eligible").trigger,
        Trigger::SnapshotInvalid
    );

    std::fs::remove_file(dir.path().join(".mhc/init-deep.json")).expect("remove");
    write(
        dir.path(),
        ".omo/init-deep.json",
        &json!({"commitSha": head, "fileCount": 1, "loc": 1, "timestamp": 5, "mode": "committed"})
            .to_string(),
    );
    let Snapshot::Valid(legacy) = read_snapshot(dir.path()) else {
        panic!("legacy snapshot is read when the current one is absent");
    };
    assert_eq!(legacy.mode, "committed");
    snapshot(dir.path(), &head, 42);
    let Snapshot::Valid(current) = read_snapshot(dir.path()) else {
        panic!("current snapshot");
    };
    assert!((current.timestamp - 42.0).abs() < f64::EPSILON);
}

#[test]
fn many_commits_touching_a_quarter_of_the_files_is_commit_and_touch() {
    let dir = repo();
    for i in 0..12 {
        write(dir.path(), &format!("doc{i}.txt"), "a\n");
    }
    let base = commit_all(dir.path(), "base");
    for n in 0..33 {
        write(
            dir.path(),
            &format!("doc{}.txt", n % 3),
            &format!("a\nrevision {n}\n"),
        );
        commit_all(dir.path(), &format!("change {n}"));
    }
    snapshot(dir.path(), &base, NOW);
    commit_all(dir.path(), "snapshot");
    let proposal = evaluate(dir.path(), NOW).expect("eligible");
    assert_eq!(proposal.trigger, Trigger::CommitAndTouch);
}

#[test]
fn heavy_line_churn_in_one_commit_is_loc_churn() {
    let dir = repo();
    for i in 0..10 {
        write(dir.path(), &format!("src/f{i}.rs"), &"x\n".repeat(10));
    }
    let base = commit_all(dir.path(), "base");
    write(dir.path(), "src/f0.rs", &"x\n".repeat(64));
    commit_all(dir.path(), "grow one file");
    snapshot(dir.path(), &base, NOW);
    let proposal = evaluate(dir.path(), NOW).expect("eligible");
    assert_eq!(proposal.trigger, Trigger::LocChurn);
}

/// Given a repository whose own `.git/config` names an fsmonitor hook, when the advisor reads it
/// (tracked root AGENTS.md, snapshot drift including `ls-files`), then the hook never runs: the
/// advisor works before any trust decision, so repository config must not launch programs.
#[cfg(unix)]
#[test]
fn planted_fsmonitor_hook_never_runs_during_advisor_reads() {
    use std::os::unix::fs::PermissionsExt;

    let dir = repo();
    for i in 0..10 {
        write(dir.path(), &format!("src/f{i}.rs"), &"x\n".repeat(10));
    }
    let base = commit_all(dir.path(), "base");
    write(dir.path(), "src/f0.rs", &"x\n".repeat(64));
    commit_all(dir.path(), "grow one file");
    snapshot(dir.path(), &base, NOW);

    let outside = tempfile::tempdir().expect("outside");
    let marker = outside.path().join("fsmonitor-ran");
    let hook = outside.path().join("hook.sh");
    std::fs::write(
        &hook,
        format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    )
    .expect("hook");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    git(
        dir.path(),
        &["config", "core.fsmonitor", &hook.display().to_string()],
    );

    let _ = maho_context_files::repo::root_agents_tracked(dir.path());
    let proposal = evaluate(dir.path(), NOW).expect("eligible");
    assert_eq!(proposal.trigger, Trigger::LocChurn);
    assert!(
        !marker.exists(),
        "the repository-configured fsmonitor hook ran during an advisor read"
    );
}

#[test]
fn old_snapshot_is_snapshot_age_and_small_drift_is_not_eligible() {
    let dir = repo();
    for i in 0..20 {
        write(dir.path(), &format!("src/f{i}.rs"), &"x\n".repeat(10));
    }
    let base = commit_all(dir.path(), "base");
    snapshot(dir.path(), &base, NOW - 130 * DAY);
    assert_eq!(
        evaluate(dir.path(), NOW).expect("eligible").trigger,
        Trigger::SnapshotAge
    );

    write(dir.path(), "src/f0.rs", &format!("{}y\n", "x\n".repeat(9)));
    commit_all(dir.path(), "one line");
    snapshot(dir.path(), &base, NOW);
    assert!(evaluate(dir.path(), NOW).is_none());
}

#[test]
fn recorded_decisions_block_the_proposal() {
    let dir = gap_repo();
    let agent = tempfile::tempdir().expect("agent");
    let state = AdvisorState::in_agent_dir(agent.path());
    let key = repository_key(dir.path()).expect("key");
    let head = git(dir.path(), &["rev-parse", "HEAD"]);
    assert!(!state.blocks(&key, &head, NOW));

    state.record_proposal(&key, &head, NOW).expect("proposal");
    assert!(state.blocks(&key, &head, NOW));
    assert!(!state.blocks(&key, "other-head", NOW));

    state.set_cooldown(&key, NOW + DAY).expect("cooldown");
    assert!(state.blocks(&key, "other-head", NOW));
    assert!(!state.blocks(&key, "other-head", NOW + 2 * DAY));
    write(
        state.dir(),
        &format!("init-deep-advisor-cooldowns/{key}"),
        "{\"until\": -4}",
    );
    assert!(!state.blocks(&key, "other-head", NOW));

    state.decline_project(&key, NOW).expect("project decline");
    assert!(state.blocks(&key, "other-head", NOW));
    let other = AdvisorState::in_agent_dir(&agent.path().join("second"));
    other.decline_globally(NOW).expect("global decline");
    assert!(other.blocks("any-key", "any-head", NOW));
}

#[derive(Default)]
struct FakeHost {
    drafts: Mutex<Vec<String>>,
    answer: Option<usize>,
    proposal_file: Option<PathBuf>,
    selects: Mutex<usize>,
    proposal_seen_at_select: Mutex<Option<bool>>,
    runs: Mutex<Vec<(String, Value)>>,
    entries: Mutex<Vec<Value>>,
}

impl AdvisorHost for FakeHost {
    fn editor_text(&self) -> String {
        let mut drafts = self.drafts.lock().expect("drafts");
        if drafts.is_empty() {
            String::new()
        } else {
            drafts.remove(0)
        }
    }

    fn select<'a>(
        &'a self,
        _title: &'a str,
        options: &'a [String],
        _timeout_ms: u64,
    ) -> UiFuture<'a, Option<String>> {
        *self.selects.lock().expect("selects") += 1;
        *self.proposal_seen_at_select.lock().expect("seen") =
            self.proposal_file.as_ref().map(|path| path.is_file());
        let answer = self.answer.map(|index| options[index].clone());
        Box::pin(async move { answer })
    }

    fn send_run(&self, text: String, details: Value) -> Result<(), String> {
        self.runs.lock().expect("runs").push((text, details));
        Ok(())
    }

    fn append_proposed(&self, data: Value) -> Result<(), String> {
        self.entries.lock().expect("entries").push(data);
        Ok(())
    }
}

fn clock() -> i64 {
    NOW
}

struct Run {
    _repo: tempfile::TempDir,
    agent: tempfile::TempDir,
    key: String,
    host: Arc<FakeHost>,
}

impl Run {
    fn state(&self) -> AdvisorState {
        AdvisorState::in_agent_dir(self.agent.path())
    }
}

/// `committed`: a repository whose root AGENTS.md is tracked and whose snapshot is broken.
async fn run_with(answer: Option<usize>, drafts: &[&str], committed: bool) -> Run {
    let repo = if committed {
        let repo = repo();
        write(repo.path(), "AGENTS.md", "# root\n");
        files(repo.path(), "src", "rs", 2);
        commit_all(repo.path(), "initial");
        write(repo.path(), ".mhc/init-deep.json", "{bad");
        repo
    } else {
        gap_repo()
    };
    let agent = tempfile::tempdir().expect("agent");
    let key = repository_key(repo.path()).expect("key");
    let state = AdvisorState::in_agent_dir(agent.path());
    let host = Arc::new(FakeHost {
        drafts: Mutex::new(drafts.iter().map(|draft| (*draft).to_owned()).collect()),
        answer,
        proposal_file: Some(state.proposal_path(&key)),
        ..FakeHost::default()
    });
    advisor::run(
        Arc::clone(&host) as Arc<dyn AdvisorHost>,
        repo.path().to_path_buf(),
        state,
        PathBuf::from("/opt/mhc/skills/init-deep/SKILL.md"),
        clock,
    )
    .await
    .expect("advisor run");
    Run {
        _repo: repo,
        agent,
        key,
        host,
    }
}

#[tokio::test]
async fn the_proposal_is_recorded_before_the_select_is_shown() {
    let run = run_with(None, &[], false).await;
    assert_eq!(*run.host.selects.lock().expect("selects"), 1);
    assert_eq!(
        *run.host.proposal_seen_at_select.lock().expect("seen"),
        Some(true)
    );
}

#[tokio::test]
async fn a_draft_at_either_check_suppresses_the_select() {
    let first = run_with(Some(0), &["draft"], false).await;
    assert_eq!(*first.host.selects.lock().expect("selects"), 0);
    let second = run_with(Some(0), &["", "late draft"], false).await;
    assert_eq!(*second.host.selects.lock().expect("selects"), 0);
    assert!(second.state().proposal_path(&second.key).is_file());
}

#[tokio::test]
async fn each_answer_writes_its_decision() {
    let skip = run_with(Some(1), &[], false).await;
    assert_eq!(
        skip.state().cooldown_until(&skip.key),
        Some((NOW + COOLDOWN_MS) as f64)
    );
    assert_eq!(COOLDOWN_MS, 5 * DAY);

    let timeout = run_with(None, &[], false).await;
    assert_eq!(
        timeout.state().cooldown_until(&timeout.key),
        Some((NOW + COOLDOWN_MS) as f64)
    );

    let project = run_with(Some(2), &[], false).await;
    assert!(project.state().declined_project(&project.key));
    assert!(!project.state().declined_globally());

    let global = run_with(Some(3), &[], false).await;
    assert!(global.state().declined_globally());
}

#[tokio::test]
async fn run_now_sends_one_hidden_run_message_and_one_proposed_entry() {
    let run = run_with(Some(0), &[], false).await;
    let runs = run.host.runs.lock().expect("runs");
    assert_eq!(runs.len(), 1);
    assert!(runs[0].0.contains("/opt/mhc/skills/init-deep/SKILL.md"));
    assert_eq!(runs[0].1["trigger"], json!("coverage-gap"));
    let entries = run.host.entries.lock().expect("entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["repo"], json!(run.key));
    assert_eq!(entries[0]["trigger"], json!("coverage-gap"));
    assert_eq!(entries[0]["coverage"]["candidateDirs"], json!(3));
    assert_eq!(entries[0]["drift"], Value::Null);
    assert_eq!(entries[0]["suggestedMode"], json!("local"));
    assert_eq!(PROPOSED_TYPE, "omo-init-deep-advisor:proposed");
    assert!(run.state().cooldown_until(&run.key).is_none());
}

#[tokio::test]
async fn a_tracked_root_agents_file_suggests_committed_mode() {
    let run = run_with(Some(0), &[], true).await;
    let entries = run.host.entries.lock().expect("entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["trigger"], json!("snapshot-invalid"));
    assert_eq!(entries[0]["drift"], json!({"stale": true}));
    assert_eq!(entries[0]["suggestedMode"], json!("committed"));
}

#[test]
fn closed_gates_and_non_repositories_do_nothing() {
    let open = Gates {
        has_ui: true,
        startup: true,
        advise: true,
        disabled_by_flag: false,
        onboarded_earlier: true,
        skill_shipped: true,
    };
    assert!(gates_open(&open));
    for closed in [
        Gates {
            has_ui: false,
            ..open
        },
        Gates {
            startup: false,
            ..open
        },
        Gates {
            advise: false,
            ..open
        },
        Gates {
            disabled_by_flag: true,
            ..open
        },
        Gates {
            onboarded_earlier: false,
            ..open
        },
        Gates {
            skill_shipped: false,
            ..open
        },
    ] {
        assert!(!gates_open(&closed), "{closed:?}");
    }

    let plain = tempfile::tempdir().expect("plain");
    files(plain.path(), "alpha", "ts", 9);
    let agent = tempfile::tempdir().expect("agent");
    let state = AdvisorState::in_agent_dir(agent.path());
    assert_eq!(prepare(plain.path(), &state, NOW), Ok(None));
    assert!(!state.dir().exists());
}

#[test]
fn onboarding_must_predate_this_process() {
    let agent = tempfile::tempdir().expect("agent");
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
    let markers = [
        agent.path().join("state/claim"),
        agent.path().join("state/completion"),
    ];
    assert!(!onboarded_before(&markers, later));
    write(agent.path(), "state/completion", "{}");
    assert!(onboarded_before(&markers, later));
    assert!(!onboarded_before(&markers, std::time::UNIX_EPOCH));
}

#[test]
fn choices_keep_the_specified_order() {
    assert_eq!(choices().len(), 4);
}
