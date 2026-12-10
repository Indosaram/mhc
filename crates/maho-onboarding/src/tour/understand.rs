//! The understanding pass behind `onboarding_understand` and `omo.onboarding.understand`
//! (spec §4.9): candidate facts proposed by a model from scan digests, kept in memory until the
//! person picks some.

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::scan::Digest;

pub type ModelFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;

/// A text-in, text-out model call without tools.
pub trait TourModel: Send + Sync {
    fn complete(&self, system: String, user: String) -> ModelFuture;
}

/// Resolves `provider/model` against a session's model registry.
pub trait ModelSource: Send + Sync {
    /// # Errors
    /// The model is unknown or cannot be used.
    fn resolve(
        &self,
        registry: Arc<dyn maho_ext_api::ModelRegistry>,
        model: &str,
        cwd: &Path,
    ) -> Result<Arc<dyn TourModel>, String>;
}

/// Bounds of one run; the defaults are the spec's suggested values.
#[derive(Clone, Copy, Debug)]
pub struct UnderstandLimits {
    pub max_candidates: usize,
    pub total: Duration,
    pub step: Duration,
    pub max_input_bytes: usize,
}

impl Default for UnderstandLimits {
    fn default() -> Self {
        Self {
            max_candidates: 10,
            total: Duration::from_secs(120),
            step: Duration::from_secs(20),
            max_input_bytes: 256 * 1024,
        }
    }
}

/// A proposed fact; `about` names a person, `None` means the project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub id: String,
    pub about: Option<String>,
    pub text: String,
    pub sessions: Vec<String>,
    pub project: Option<String>,
}

impl Candidate {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "about": self.about,
            "text": self.text,
            "sessions": self.sessions,
            "project": self.project,
        })
    }

    /// `- [<id>] (<about NAME | project>, from <n> sessions) <text>`.
    pub fn line(&self) -> String {
        let about = self
            .about
            .as_deref()
            .map_or_else(|| "project".to_owned(), |name| format!("about {name}"));
        format!(
            "- [{}] ({about}, from {} sessions) {}",
            self.id,
            self.sessions.len(),
            self.text
        )
    }
}

/// One group of digests the model reads at once.
#[derive(Clone, Debug)]
pub struct Step {
    pub id: String,
    pub label: String,
    pub project: Option<String>,
    pub keys: Vec<String>,
}

impl Step {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "label": self.label,
            "project": self.project,
            "sessions": self.keys.len(),
        })
    }
}

/// Progress of a run, for the desktop event stream.
#[derive(Clone, Debug)]
pub enum Progress {
    StepStarted(Step),
    StepDone(Step),
    StepFailed {
        step: Step,
        reason: String,
        retrying: bool,
    },
    StepSkipped(Step),
    Fact(Candidate),
    Budget(&'static str),
}

/// The outcome of one run.
#[derive(Clone, Debug, Default)]
pub struct Understanding {
    pub id: String,
    pub steps: Vec<String>,
    pub candidates: Vec<Candidate>,
    pub fallback: bool,
    pub stopped: bool,
    pub bytes_read: usize,
}

impl Understanding {
    /// The tool's text: `understanding <id>`, the finished steps, then the candidates or the
    /// scan-only fallback line.
    pub fn render(&self) -> String {
        let mut out = vec![format!("understanding {}", self.id)];
        out.extend(self.steps.iter().map(|label| format!("step: {label}")));
        if self.fallback {
            out.push(
                "The model could not read the sessions; continue from the scan results only."
                    .to_owned(),
            );
        } else {
            let count = self.candidates.len();
            let noun = if count == 1 { "fact" } else { "facts" };
            out.push(format!("{count} candidate {noun} (nothing is saved yet):"));
            out.extend(self.candidates.iter().map(Candidate::line));
        }
        out.join("\n")
    }

    pub fn details(&self) -> Value {
        let mut details = json!({
            "understandId": self.id,
            "candidates": self.candidates.iter().map(Candidate::to_json).collect::<Vec<_>>(),
        });
        if self.fallback {
            details["fallback"] = json!("scan_only");
        }
        details
    }
}

/// Stops a run from outside (abort signal or the stop RPC) and skips projects.
#[derive(Clone, Default)]
pub struct RunControl {
    stopped: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
    skipped: Arc<Mutex<BTreeSet<String>>>,
}

impl RunControl {
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub fn skip(&self, project: &str) {
        self.skipped
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(project.to_owned());
    }

    fn is_skipped(&self, project: Option<&str>) -> bool {
        project.is_some_and(|project| {
            self.skipped
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(project)
        })
    }

    pub async fn stopped(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_stopped() {
                return;
            }
            notified.await;
        }
    }
}

/// Groups digests into steps: one per project with two or more sessions, plus one for the
/// single-session projects together.
pub fn plan_steps(digests: &[Digest]) -> Vec<Step> {
    let mut by_project: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for digest in digests {
        by_project
            .entry(digest.cwd.clone())
            .or_default()
            .push(digest.key.clone());
    }
    let mut steps = Vec::new();
    let mut singles = Vec::new();
    for (project, keys) in by_project {
        if keys.len() >= 2 {
            steps.push(Step {
                id: format!("s{}", steps.len() + 1),
                label: project.clone(),
                project: Some(project),
                keys,
            });
        } else {
            singles.extend(keys);
        }
    }
    if !singles.is_empty() {
        steps.push(Step {
            id: format!("s{}", steps.len() + 1),
            label: "single-session projects".to_owned(),
            project: None,
            keys: singles,
        });
    }
    steps
}

const SYSTEM_PROMPT: &str = "You are given short digests of someone's past coding-agent sessions, \
each with a session key. Propose facts about the person or about the project that would still \
be useful to know weeks from now: stable preferences, conventions, recurring tools, decisions. \
Skip anything temporary, speculative, or secret. Every fact must be supported by at least two of \
the sessions you were given, and must list their keys.\n\
Reply with JSON Lines only, one object per line and nothing else: \
{\"text\": one plain sentence, \"about\": the person's name or null for a project fact, \
\"sessions\": [session keys]}. Reply with nothing when no fact qualifies.";

fn step_input(step: &Step, digests: &[Digest], budget: &mut usize) -> String {
    let mut text = String::new();
    if let Some(project) = &step.project
        && let Ok(agents) = std::fs::read_to_string(PathBuf::from(project).join("AGENTS.md"))
    {
        let agents: String = agents.chars().take(16 * 1024).collect();
        if agents.len() <= *budget {
            *budget -= agents.len();
            text.push_str("Project AGENTS.md:\n");
            text.push_str(&agents);
            text.push_str("\n\n");
        }
    }
    text.push_str("Session digests:\n");
    for digest in digests.iter().filter(|d| step.keys.contains(&d.key)) {
        let line = digest.to_json_line();
        if line.len() > *budget {
            break;
        }
        *budget -= line.len();
        text.push_str(&line);
        text.push('\n');
    }
    text
}

fn parse_reply(reply: &str, step: &Step) -> Vec<(Option<String>, String, Vec<String>)> {
    let allowed: BTreeSet<&str> = step.keys.iter().map(String::as_str).collect();
    reply
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter_map(|value| {
            let text = value.get("text")?.as_str()?.trim().to_owned();
            if text.is_empty() {
                return None;
            }
            let about = value
                .get("about")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned);
            let sessions: BTreeSet<String> = value
                .get("sessions")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .filter(|key| allowed.contains(key))
                .map(str::to_owned)
                .collect();
            (sessions.len() >= 2).then(|| (about, text, sessions.into_iter().collect()))
        })
        .collect()
}

/// Runs the understanding pass over `digests`; `progress` also gets the input bytes read so far.
pub async fn understand(
    id: String,
    digests: &[Digest],
    model: &dyn TourModel,
    limits: UnderstandLimits,
    control: &RunControl,
    progress: &(dyn Fn(usize, Progress) + Send + Sync),
) -> Understanding {
    let started = Instant::now();
    let mut result = Understanding {
        id,
        ..Understanding::default()
    };
    let mut budget = limits.max_input_bytes;
    for step in plan_steps(digests) {
        if control.is_stopped() {
            result.stopped = true;
            break;
        }
        if control.is_skipped(step.project.as_deref()) {
            progress(result.bytes_read, Progress::StepSkipped(step));
            continue;
        }
        if result.candidates.len() >= limits.max_candidates {
            progress(result.bytes_read, Progress::Budget("max_facts"));
            break;
        }
        let Some(left) = limits.total.checked_sub(started.elapsed()) else {
            progress(result.bytes_read, Progress::Budget("total_ms"));
            break;
        };
        if budget == 0 {
            progress(result.bytes_read, Progress::Budget("read_bytes"));
            break;
        }
        let before = budget;
        let input = step_input(&step, digests, &mut budget);
        result.bytes_read += before - budget;
        progress(result.bytes_read, Progress::StepStarted(step.clone()));
        let mut reply = None;
        for attempt in 0..2 {
            let call = model.complete(SYSTEM_PROMPT.to_owned(), input.clone());
            let outcome = tokio::select! {
                outcome = tokio::time::timeout(limits.step.min(left), call) => outcome,
                () = control.stopped() => {
                    result.stopped = true;
                    break;
                }
            };
            match outcome {
                Ok(Ok(text)) => {
                    reply = Some(text);
                    break;
                }
                Ok(Err(reason)) => progress(
                    result.bytes_read,
                    Progress::StepFailed {
                        step: step.clone(),
                        reason,
                        retrying: attempt == 0,
                    },
                ),
                Err(_) => {
                    progress(result.bytes_read, Progress::Budget("step_ms"));
                    progress(
                        result.bytes_read,
                        Progress::StepFailed {
                            step: step.clone(),
                            reason: "the model did not answer in time".to_owned(),
                            retrying: attempt == 0,
                        },
                    );
                }
            }
        }
        if result.stopped {
            break;
        }
        let Some(reply) = reply else {
            result.fallback = true;
            result.candidates.clear();
            break;
        };
        for (about, text, sessions) in parse_reply(&reply, &step) {
            if result.candidates.len() >= limits.max_candidates {
                progress(result.bytes_read, Progress::Budget("max_facts"));
                break;
            }
            let candidate = Candidate {
                id: format!("c{}", result.candidates.len() + 1),
                about,
                text,
                sessions,
                project: step.project.clone(),
            };
            progress(result.bytes_read, Progress::Fact(candidate.clone()));
            result.candidates.push(candidate);
        }
        result.steps.push(step.label.clone());
        progress(result.bytes_read, Progress::StepDone(step));
    }
    result
}

/// Open understandings of this process, by id.
#[derive(Default)]
pub struct CandidateStore {
    open: Mutex<HashMap<String, Vec<Candidate>>>,
}

impl CandidateStore {
    pub fn insert(&self, id: &str, candidates: Vec<Candidate>) {
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.to_owned(), candidates);
    }

    pub fn get(&self, id: &str) -> Option<Vec<Candidate>> {
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    pub fn close(&self, id: &str) {
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
    }
}
