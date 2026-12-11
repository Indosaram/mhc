use maho_ulw_loop::{Invocation, Outcome, run_with};
use serde_json::{Value, json};
use std::path::Path;
use tempfile::TempDir;

pub const SID: &str = "qa7";

/// A fresh temp directory used as the repo root of one test.
pub struct Workspace {
    dir: TempDir,
}

pub fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("stdout holds one JSON document")
}

impl Workspace {
    pub fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("temp dir"),
        }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Runs exactly `args` with the given env and nothing else.
    pub fn raw(&self, env: &[(&str, &str)], args: &[&str]) -> Outcome {
        let mut invocation = Invocation::new(self.path(), args);
        for (name, value) in env {
            invocation = invocation.with_env(name, value);
        }
        run_with(&invocation)
    }

    /// Runs `args` in session `qa7` with `--json`.
    pub fn run(&self, args: &[&str]) -> Outcome {
        let mut full: Vec<&str> = args.to_vec();
        full.extend(["--session-id", SID, "--json"]);
        run_with(&Invocation::new(self.path(), &full))
    }

    /// The success document of `args`; fails the test on a non-zero exit.
    pub fn ok(&self, args: &[&str]) -> Value {
        let outcome = self.run(args);
        assert_eq!(
            outcome.code, 0,
            "{args:?} failed: stdout {} stderr {}",
            outcome.stdout, outcome.stderr
        );
        let doc = parse(&outcome.stdout);
        assert_eq!(doc["ok"], json!(true), "{args:?} printed {doc}");
        doc
    }

    /// The `error` object of `args`; fails the test unless it exits 1 with an error document.
    pub fn err(&self, args: &[&str]) -> Value {
        let outcome = self.run(args);
        assert_eq!(
            outcome.code, 1,
            "{args:?} should fail: stdout {} stderr {}",
            outcome.stdout, outcome.stderr
        );
        let doc = parse(&outcome.stdout);
        assert_eq!(doc["ok"], json!(false), "{args:?} printed {doc}");
        doc["error"].clone()
    }

    pub fn write(&self, relative: &str, text: &str) {
        let path = self.path().join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create parents");
        std::fs::write(path, text).expect("write file");
    }

    pub fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.path().join(relative)).expect("read file")
    }

    pub fn state(&self, relative: &str) -> String {
        self.read(&format!(".omo/ulw-loop/{SID}/{relative}"))
    }

    /// The ledger view, one parsed entry per line.
    pub fn ledger(&self) -> Vec<Value> {
        self.state("ledger.jsonl")
            .lines()
            .map(|line| serde_json::from_str(line).expect("ledger line"))
            .collect()
    }

    pub fn pass(&self, goal: &str, criterion: &str) -> Value {
        self.ok(&[
            "record-evidence",
            "--goal-id",
            goal,
            "--criterion-id",
            criterion,
            "--status",
            "pass",
            "--evidence",
            "observed it working",
        ])
    }

    pub fn pass_all(&self, goal: &str) {
        for criterion in ["C001", "C002", "C003"] {
            self.pass(goal, criterion);
        }
    }

    /// The attempt directory `status` reports for the active story.
    pub fn attempt_dir(&self) -> String {
        self.ok(&["status"])["currentAttemptDir"]
            .as_str()
            .expect("an active story has an attempt dir")
            .to_owned()
    }

    /// Writes the artifacts a gate needs inside `attempt_dir` and returns a gate that validates.
    pub fn valid_gate(&self, attempt_dir: &str, criteria: usize) -> Value {
        for name in ["cli-transcript.txt", "data-diff.txt", "gate-review.md"] {
            self.write(&format!("{attempt_dir}/{name}"), "recorded output\n");
        }
        json!({
            "manualQa": {
                "by": "main-session",
                "status": "passed",
                "evidence": "ran the commands by hand and read the output",
                "artifactRefs": [
                    {"id": "t1", "kind": "cli-transcript", "description": "terminal session",
                     "path": format!("{attempt_dir}/cli-transcript.txt")},
                    {"id": "d1", "kind": "data-diff", "description": "state before and after",
                     "path": format!("{attempt_dir}/data-diff.txt")}
                ],
                "surfaceEvidence": [
                    {"id": "S1", "criterionRef": "C001", "surface": "cli",
                     "invocation": "mhc ulw-loop status", "verdict": "passed",
                     "artifactRefs": ["t1"]}
                ],
                "adversarialCases": []
            },
            "gateReview": {
                "by": "category:deep-high",
                "recommendation": "APPROVE",
                "reportPath": format!("{attempt_dir}/gate-review.md"),
                "evidence": "the reviewer approved the change",
                "blockers": []
            },
            "iteration": {
                "fullRerun": true,
                "status": "passed",
                "rerunCommands": ["cargo nextest run"],
                "evidence": "the full rerun passed"
            },
            "criteriaCoverage": {
                "totalCriteria": criteria,
                "passCount": criteria,
                "originalIntent": "ship the change",
                "desiredOutcome": "the change works",
                "userOutcomeReview": "checked against the brief",
                "adversarialClassesCovered": []
            }
        })
    }

    /// Creates a one-story plan, starts the story, passes its criteria and completes the plan
    /// with a valid gate. Returns the story id.
    pub fn finish_single_story_plan(&self) -> String {
        self.ok(&["create-goals", "--brief", "- ship it"]);
        let started = self.ok(&["complete-goals"]);
        let goal = started["goal"]["id"].as_str().expect("goal id").to_owned();
        self.pass_all(&goal);
        let gate = self.valid_gate(&self.attempt_dir(), 3).to_string();
        self.ok(&[
            "checkpoint",
            "--goal-id",
            &goal,
            "--status",
            "complete",
            "--evidence",
            "everything verified",
            "--quality-gate-json",
            &gate,
        ]);
        goal
    }
}
