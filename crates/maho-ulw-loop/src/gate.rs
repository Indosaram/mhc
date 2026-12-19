//! Quality gate validation for final and batch-closing checkpoints, and the gate template printed by
//! `checkpoint --print-template`. Every defect is collected before failing.

use crate::args::json_or_path;
use crate::error::{UlwError, UlwResult};
use serde_json::{Map, Value, json};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

const MAX_LISTED_DEFECTS: usize = 25;
const PLACEHOLDER_WORDS: [&str; 5] = ["placeholder", "todo", "tbd", "n/a", "stub"];
const ARTIFACT_KINDS: [&str; 6] = [
    "cli-transcript",
    "log",
    "screenshot",
    "image",
    "http-dump",
    "data-diff",
];
const SURFACES: [&str; 6] = ["cli", "http", "tmux", "browser", "gui", "data"];

/// Which toolkit surface the gate is validated for (`OMO_AGENT_TOOLKIT_SURFACE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Lazycodex,
    OmoSenpi,
}

impl Surface {
    pub fn from_env(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some("omo-senpi") => Self::OmoSenpi,
            _ => Self::Lazycodex,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Lazycodex => "lazycodex",
            Self::OmoSenpi => "omo-senpi",
        }
    }

    pub fn manual_qa_by(self) -> &'static [&'static str] {
        match self {
            Self::Lazycodex => &["lazycodex-qa-executor", "main-session"],
            Self::OmoSenpi => &["main-session", "omo-native-qa-executor"],
        }
    }

    pub fn gate_review_by(self) -> &'static [&'static str] {
        match self {
            Self::Lazycodex => &[
                "lazycodeqa-gate-reviewer",
                "category:deep",
                // Legacy split names (omo #16620): gate evidence written before the merge still
                // names them.
                "category:deep-high",
                "category:deep-low",
                "category:unspecified-high",
                "category:unspecified-low",
                "main-session",
            ],
            Self::OmoSenpi => &[
                "category:deep",
                // Legacy split names (omo #16620): gate evidence written before the merge still
                // names them.
                "category:deep-high",
                "category:deep-low",
                "category:unspecified-high",
                "category:unspecified-low",
            ],
        }
    }

    pub fn code_review_by(self) -> &'static [&'static str] {
        match self {
            Self::Lazycodex => &["lazycodex-code-reviewer", "main-session"],
            Self::OmoSenpi => &[],
        }
    }
}

/// Where the gate is checked: cwd for file checks and the attempt dir artifacts must live in.
#[derive(Debug, Clone)]
pub struct GateContext {
    pub surface: Surface,
    pub repo_root: PathBuf,
    pub attempt_dir: Option<String>,
}

/// Reads `--quality-gate-json`; unusable input is `ulw_loop_json_input_invalid`.
pub fn parse_gate_arg(value: &str, repo_root: &Path) -> UlwResult<Value> {
    json_or_path(value, repo_root).map_err(|error| {
        UlwError::new(
            "ulw_loop_json_input_invalid",
            error.describe("--quality-gate-json"),
        )
    })
}

fn is_placeholder(text: &str) -> bool {
    let lowered = text.trim().to_ascii_lowercase();
    PLACEHOLDER_WORDS.contains(&lowered.as_str())
        || (lowered.starts_with("<replace:") && lowered.ends_with('>'))
}

/// Normalizes a path lexically, relative to the repo root when it lies inside it.
fn lexical_relative(repo_root: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    let path = path.strip_prefix(repo_root).unwrap_or(path);
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

struct Checker<'a> {
    context: &'a GateContext,
    defects: Vec<(String, String)>,
    failed: HashSet<String>,
}

impl Checker<'_> {
    fn defect(&mut self, field: &str, message: impl Into<String>) {
        let message = message.into();
        self.failed.insert(field.to_owned());
        if !self
            .defects
            .iter()
            .any(|(f, m)| f == field && *m == message)
        {
            self.defects.push((field.to_owned(), message));
        }
    }

    fn object<'v>(
        &mut self,
        parent: &'v Value,
        key: &str,
        field: &str,
    ) -> Option<&'v Map<String, Value>> {
        match parent.get(key) {
            Some(Value::Object(object)) => Some(object),
            Some(_) => {
                self.defect(field, "must be an object");
                None
            }
            None => {
                self.defect(field, "is required");
                None
            }
        }
    }

    fn text(&mut self, object: &Map<String, Value>, key: &str, field: &str) -> Option<String> {
        match object.get(key) {
            Some(Value::String(text)) if !text.trim().is_empty() => {
                if is_placeholder(text) {
                    self.defect(
                        field,
                        format!("is a placeholder ({}); fill in real content", text.trim()),
                    );
                    None
                } else {
                    Some(text.trim().to_owned())
                }
            }
            Some(Value::String(_)) => {
                self.defect(field, "must not be blank");
                None
            }
            Some(_) => {
                self.defect(field, "must be a string");
                None
            }
            None => {
                self.defect(field, "is required");
                None
            }
        }
    }

    fn equals(
        &mut self,
        object: &Map<String, Value>,
        key: &str,
        field: &str,
        expected: &str,
    ) -> Option<()> {
        match object.get(key).and_then(Value::as_str) {
            Some(value) if value == expected => Some(()),
            Some("not_applicable") if expected == "passed" => {
                self.defect(field, "is not_applicable; a passing gate needs \"passed\"");
                None
            }
            Some(value) => {
                self.defect(field, format!("must be \"{expected}\", got \"{value}\""));
                None
            }
            None => {
                self.defect(field, format!("must be \"{expected}\""));
                None
            }
        }
    }

    fn one_of(
        &mut self,
        object: &Map<String, Value>,
        key: &str,
        field: &str,
        allowed: &[&str],
    ) -> Option<String> {
        let value = self.text(object, key, field)?;
        if allowed.contains(&value.as_str()) {
            Some(value)
        } else {
            self.defect(
                field,
                format!("\"{value}\" is not one of: {}", allowed.join(", ")),
            );
            None
        }
    }

    fn empty_blockers(&mut self, object: &Map<String, Value>, field: &str) {
        match object.get("blockers") {
            Some(Value::Array(items)) if items.is_empty() => {}
            Some(Value::Array(_)) => self.defect(field, "must be empty for an approving review"),
            Some(_) => self.defect(field, "must be an array"),
            None => self.defect(field, "is required (use [] when there are none)"),
        }
    }

    fn file(&mut self, path: &str, field: &str) {
        let absolute = self.context.repo_root.join(path);
        let present = std::fs::metadata(&absolute)
            .map(|meta| meta.is_file() && meta.len() > 0)
            .unwrap_or(false);
        if !present {
            self.defect(field, format!("file {path} does not exist or is empty"));
            return;
        }
        if let Some(dir) = &self.context.attempt_dir {
            let relative = lexical_relative(&self.context.repo_root, path);
            if !relative.starts_with(lexical_relative(&self.context.repo_root, dir)) {
                self.defect(
                    field,
                    format!("{path} lies outside the current attempt directory {dir}"),
                );
            }
        }
    }

    fn known_refs(
        &mut self,
        entry: &Map<String, Value>,
        field: &str,
        known: &HashMap<String, String>,
    ) -> Option<Vec<String>> {
        let Some(Value::Array(items)) = entry.get("artifactRefs") else {
            self.defect(field, "must be a non-empty array of artifact ids");
            return None;
        };
        if items.is_empty() {
            self.defect(field, "must be a non-empty array of artifact ids");
            return None;
        }
        let mut refs = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let item_field = format!("{field}[{index}]");
            match item.as_str().map(str::trim) {
                Some(id) if known.contains_key(id) => refs.push(id.to_owned()),
                Some(id) if !id.is_empty() => {
                    self.defect(&item_field, format!("unknown artifact id \"{id}\""))
                }
                _ => self.defect(&item_field, "must be a non-empty artifact id string"),
            }
        }
        Some(refs)
    }

    fn manual_qa(&mut self, gate: &Value) {
        let Some(qa) = self.object(gate, "manualQa", "manualQa") else {
            return;
        };
        let surface = self.context.surface;
        self.one_of(qa, "by", "manualQa.by", surface.manual_qa_by());
        self.equals(qa, "status", "manualQa.status", "passed");
        self.text(qa, "evidence", "manualQa.evidence");
        let mut known: HashMap<String, String> = HashMap::new();
        match qa.get("artifactRefs") {
            Some(Value::Array(items)) if !items.is_empty() => {
                for (index, item) in items.iter().enumerate() {
                    let field = format!("manualQa.artifactRefs[{index}]");
                    let Some(object) = item.as_object() else {
                        self.defect(&field, "must be an object");
                        continue;
                    };
                    let id = self.text(object, "id", &format!("{field}.id"));
                    let kind = self.text(object, "kind", &format!("{field}.kind"));
                    self.text(object, "description", &format!("{field}.description"));
                    let path = self.text(object, "path", &format!("{field}.path"));
                    let kind = kind.filter(|kind| {
                        let ok = ARTIFACT_KINDS.contains(&kind.as_str());
                        if !ok {
                            self.defect(
                                &format!("{field}.kind"),
                                format!(
                                    "\"{kind}\" is not one of: {}. Review and QA reports belong in reportPath, not artifactRefs",
                                    ARTIFACT_KINDS.join(", ")
                                ),
                            );
                        }
                        ok
                    });
                    if let Some(path) = &path {
                        self.file(path, &format!("{field}.path"));
                    }
                    if let Some(id) = id {
                        match known.entry(id) {
                            Entry::Occupied(taken) => self.defect(
                                &format!("{field}.id"),
                                format!("duplicate artifact id \"{}\"", taken.key()),
                            ),
                            Entry::Vacant(free) => {
                                free.insert(kind.unwrap_or_default());
                            }
                        }
                    }
                }
            }
            _ => self.defect(
                "manualQa.artifactRefs",
                "must be a non-empty array of artifact objects",
            ),
        }
        match qa.get("surfaceEvidence") {
            Some(Value::Array(items)) if !items.is_empty() => {
                for (index, item) in items.iter().enumerate() {
                    let field = format!("manualQa.surfaceEvidence[{index}]");
                    let Some(object) = item.as_object() else {
                        self.defect(&field, "must be an object");
                        continue;
                    };
                    self.text(object, "id", &format!("{field}.id"));
                    self.text(object, "criterionRef", &format!("{field}.criterionRef"));
                    let surface_name =
                        self.one_of(object, "surface", &format!("{field}.surface"), &SURFACES);
                    self.text(object, "invocation", &format!("{field}.invocation"));
                    self.equals(object, "verdict", &format!("{field}.verdict"), "passed");
                    let refs_field = format!("{field}.artifactRefs");
                    let refs = self.known_refs(object, &refs_field, &known);
                    if let (Some(surface_name), Some(refs)) = (surface_name, refs) {
                        let compatible: &[&str] = match surface_name.as_str() {
                            "cli" | "tmux" => &["cli-transcript", "log"],
                            "http" => &["http-dump"],
                            "browser" | "gui" => &["screenshot", "image"],
                            _ => &["data-diff"],
                        };
                        for id in refs {
                            let kind = known.get(&id).cloned().unwrap_or_default();
                            if !kind.is_empty() && !compatible.contains(&kind.as_str()) {
                                self.defect(
                                    &refs_field,
                                    format!(
                                        "artifact \"{id}\" of kind {kind} cannot back the {surface_name} surface (expected {})",
                                        compatible.join(" or ")
                                    ),
                                );
                            }
                        }
                    }
                }
            }
            _ => self.defect("manualQa.surfaceEvidence", "must be a non-empty array"),
        }
        match qa.get("adversarialCases") {
            Some(Value::Array(items)) => {
                for (index, item) in items.iter().enumerate() {
                    let field = format!("manualQa.adversarialCases[{index}]");
                    let Some(object) = item.as_object() else {
                        self.defect(&field, "must be an object");
                        continue;
                    };
                    self.text(object, "id", &format!("{field}.id"));
                    self.text(object, "criterionRef", &format!("{field}.criterionRef"));
                    self.text(object, "scenario", &format!("{field}.scenario"));
                    self.text(
                        object,
                        "expectedBehavior",
                        &format!("{field}.expectedBehavior"),
                    );
                    match object.get("verdict").and_then(Value::as_str) {
                        Some("passed") => {}
                        Some("not_applicable") => {
                            self.text(object, "reason", &format!("{field}.reason"));
                        }
                        _ => self.defect(
                            &format!("{field}.verdict"),
                            "must be \"passed\", or \"not_applicable\" with a reason",
                        ),
                    }
                    self.known_refs(object, &format!("{field}.artifactRefs"), &known);
                }
            }
            Some(_) => self.defect("manualQa.adversarialCases", "must be an array"),
            None => self.defect(
                "manualQa.adversarialCases",
                "is required (use [] when there are none)",
            ),
        }
    }

    fn review(&mut self, gate: &Value, key: &str, allowed_by: &[&str], code_review: bool) {
        let Some(review) = self.object(gate, key, key) else {
            return;
        };
        self.one_of(review, "by", &format!("{key}.by"), allowed_by);
        self.equals(
            review,
            "recommendation",
            &format!("{key}.recommendation"),
            "APPROVE",
        );
        if code_review {
            self.one_of(
                review,
                "codeQualityStatus",
                &format!("{key}.codeQualityStatus"),
                &["CLEAR", "WATCH"],
            );
        }
        if let Some(path) = self.text(review, "reportPath", &format!("{key}.reportPath")) {
            self.file(&path, &format!("{key}.reportPath"));
        }
        self.text(review, "evidence", &format!("{key}.evidence"));
        self.empty_blockers(review, &format!("{key}.blockers"));
    }

    fn iteration(&mut self, gate: &Value) {
        let Some(iteration) = self.object(gate, "iteration", "iteration") else {
            return;
        };
        if iteration.get("fullRerun").and_then(Value::as_bool) != Some(true) {
            self.defect("iteration.fullRerun", "must be true");
        }
        self.equals(iteration, "status", "iteration.status", "passed");
        match iteration.get("rerunCommands") {
            Some(Value::Array(items)) if !items.is_empty() => {
                for (index, item) in items.iter().enumerate() {
                    let field = format!("iteration.rerunCommands[{index}]");
                    match item.as_str() {
                        Some(text) if !text.trim().is_empty() && !is_placeholder(text) => {}
                        _ => self.defect(&field, "must be a real, non-empty command"),
                    }
                }
            }
            _ => self.defect(
                "iteration.rerunCommands",
                "must be a non-empty array of commands",
            ),
        }
        self.text(iteration, "evidence", "iteration.evidence");
    }

    fn coverage(&mut self, gate: &Value) {
        let Some(coverage) = self.object(gate, "criteriaCoverage", "criteriaCoverage") else {
            return;
        };
        let number = |checker: &mut Self, key: &str| -> Option<f64> {
            let field = format!("criteriaCoverage.{key}");
            match coverage.get(key).and_then(Value::as_f64) {
                Some(value) if value >= 0.0 => Some(value),
                _ => {
                    checker.defect(&field, "must be a non-negative number");
                    None
                }
            }
        };
        let total = number(self, "totalCriteria");
        let pass = number(self, "passCount");
        if let (Some(total), Some(pass)) = (total, pass)
            && pass < total
        {
            self.defect(
                "criteriaCoverage.passCount",
                format!("passCount {pass} is below totalCriteria {total}"),
            );
        }
        for key in ["originalIntent", "desiredOutcome", "userOutcomeReview"] {
            self.text(coverage, key, &format!("criteriaCoverage.{key}"));
        }
        match coverage.get("adversarialClassesCovered") {
            Some(Value::Array(items)) => {
                for (index, item) in items.iter().enumerate() {
                    if item.as_str().is_none_or(|text| text.trim().is_empty()) {
                        self.defect(
                            &format!("criteriaCoverage.adversarialClassesCovered[{index}]"),
                            "must be a non-empty string",
                        );
                    }
                }
            }
            Some(_) => self.defect(
                "criteriaCoverage.adversarialClassesCovered",
                "must be an array",
            ),
            None => self.defect(
                "criteriaCoverage.adversarialClassesCovered",
                "is required (use [] when none apply)",
            ),
        }
    }
}

/// The gate object itself, unwrapping a top-level `qualityGate` key.
pub fn unwrap_gate(gate: &Value) -> &Value {
    gate.get("qualityGate").unwrap_or(gate)
}

/// Validates a gate; `None` (no gate given) reports every section missing.
pub fn validate(gate: Option<&Value>, context: &GateContext) -> UlwResult<Value> {
    let null = Value::Null;
    let gate = gate.map(unwrap_gate).unwrap_or(&null);
    let mut checker = Checker {
        context,
        defects: Vec::new(),
        failed: HashSet::new(),
    };
    checker.manual_qa(gate);
    checker.review(gate, "gateReview", context.surface.gate_review_by(), false);
    match (context.surface, gate.get("codeReview")) {
        (Surface::OmoSenpi, Some(_)) => checker.defect(
            "codeReview",
            "is not accepted on the omo-senpi surface; drop the section",
        ),
        (Surface::Lazycodex, Some(_)) => {
            checker.review(gate, "codeReview", context.surface.code_review_by(), true)
        }
        _ => {}
    }
    checker.iteration(gate);
    checker.coverage(gate);
    if checker.defects.is_empty() {
        return Ok(gate.clone());
    }
    Err(defects_error(checker.defects))
}

fn defects_error(defects: Vec<(String, String)>) -> UlwError {
    let truncated = defects.len() > MAX_LISTED_DEFECTS;
    let listed: Vec<(String, String)> = defects.into_iter().take(MAX_LISTED_DEFECTS).collect();
    let count = if truncated {
        format!("{}+", listed.len())
    } else {
        listed.len().to_string()
    };
    let mut message = format!("quality gate rejected: {count} defect(s)");
    for (field, text) in &listed {
        message.push_str(&format!("\n- {field}: {text}"));
    }
    let fields: Vec<Value> = listed
        .iter()
        .map(|(field, text)| json!({ "field": field, "message": text }))
        .collect();
    let mut details = json!({ "field": listed[0].0, "fields": fields });
    if truncated {
        details["truncated"] = Value::Bool(true);
    }
    UlwError::new("ULW_LOOP_QUALITY_GATE_INVALID", message).with_details(details)
}

/// Merges a snapshot error into a gate error, keeping one `ULW_LOOP_QUALITY_GATE_INVALID`.
pub fn merge_errors(gate: UlwError, other: UlwError) -> UlwError {
    let mut details = gate.details.unwrap_or_else(|| json!({}));
    details["snapshotError"] = json!({
        "code": other.code,
        "message": other.message,
        "details": other.details,
    });
    UlwError::new(
        "ULW_LOOP_QUALITY_GATE_INVALID",
        format!("{}\n{}: {}", gate.message, other.code, other.message),
    )
    .with_details(details)
}

/// The `checkpoint --print-template` gate: complete in shape, with placeholders that fail
/// validation until replaced.
pub fn template(surface: Surface, attempt_dir: &str) -> Value {
    let gate_by = match surface {
        Surface::Lazycodex => "main-session",
        Surface::OmoSenpi => "category:deep",
    };
    json!({
        "manualQa": {
            "by": "main-session",
            "status": "passed",
            "evidence": "<replace:what you exercised by hand and what you observed>",
            "artifactRefs": [
                {
                    "id": "cli-transcript",
                    "kind": "cli-transcript",
                    "description": "<replace:what the transcript shows>",
                    "path": format!("{attempt_dir}/cli-transcript.txt"),
                },
                {
                    "id": "data-diff",
                    "kind": "data-diff",
                    "description": "<replace:what the data diff shows>",
                    "path": format!("{attempt_dir}/data-diff.txt"),
                },
            ],
            "surfaceEvidence": [
                {
                    "id": "S1",
                    "criterionRef": "<replace:goalId/criterionId>",
                    "surface": "cli",
                    "invocation": "<replace:exact command you ran>",
                    "verdict": "passed",
                    "artifactRefs": ["cli-transcript"],
                },
                {
                    "id": "S2",
                    "criterionRef": "<replace:goalId/criterionId>",
                    "surface": "data",
                    "invocation": "<replace:how the data change was captured>",
                    "verdict": "passed",
                    "artifactRefs": ["data-diff"],
                },
            ],
            "adversarialCases": [
                {
                    "id": "A1",
                    "criterionRef": "<replace:goalId/criterionId>",
                    "scenario": "<replace:hostile or malformed input tried>",
                    "expectedBehavior": "<replace:what must happen>",
                    "verdict": "not_applicable",
                    "reason": "<replace:why it does not apply, or switch verdict to passed>",
                    "artifactRefs": ["cli-transcript"],
                },
            ],
        },
        "gateReview": {
            "by": gate_by,
            "recommendation": "APPROVE",
            "reportPath": format!("{attempt_dir}/gate-review.md"),
            "evidence": "<replace:reviewer verdict summary>",
            "blockers": [],
        },
        "iteration": {
            "fullRerun": true,
            "status": "passed",
            "rerunCommands": ["<replace:command that reruns the full check>"],
            "evidence": "<replace:result of the full rerun>",
        },
        "criteriaCoverage": {
            "totalCriteria": 0,
            "passCount": 0,
            "originalIntent": "<replace:the user's original intent>",
            "desiredOutcome": "<replace:the outcome they wanted>",
            "userOutcomeReview": "<replace:how the delivered result meets it>",
            "adversarialClassesCovered": [],
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(surface: Surface) -> GateContext {
        GateContext {
            surface,
            repo_root: PathBuf::from("."),
            attempt_dir: None,
        }
    }

    #[test]
    fn placeholder_spellings_are_not_content_but_real_sentences_are() {
        // Given the spellings the gate refuses and one real sentence.
        // When each is checked.
        // Then the spellings are placeholders and the sentence is not.
        for text in [
            "placeholder",
            "TODO",
            " tbd ",
            "n/a",
            "Stub",
            "<replace:fill me in>",
        ] {
            assert!(is_placeholder(text), "{text}");
        }
        assert!(!is_placeholder("ran the migration by hand"));
    }

    #[test]
    fn the_surface_follows_the_env_value_and_defaults_to_lazycodex() {
        // Given env values for the surface.
        // When they are mapped.
        // Then only omo-senpi changes the surface.
        assert_eq!(Surface::from_env(Some("omo-senpi")), Surface::OmoSenpi);
        assert_eq!(Surface::from_env(Some(" omo-senpi ")), Surface::OmoSenpi);
        assert_eq!(Surface::from_env(Some("lazycodex")), Surface::Lazycodex);
        assert_eq!(Surface::from_env(Some("whatever")), Surface::Lazycodex);
        assert_eq!(Surface::from_env(None), Surface::Lazycodex);
    }

    #[test]
    fn an_absent_gate_reports_each_required_section() {
        // Given no gate at all.
        // When it is validated.
        let error = validate(None, &context(Surface::Lazycodex)).expect_err("a missing gate");
        // Then the four sections are reported and the message opens with the count.
        assert_eq!(error.code, "ULW_LOOP_QUALITY_GATE_INVALID");
        assert!(
            error.message.starts_with("quality gate rejected: 4 defect"),
            "{}",
            error.message
        );
        let details = error.details.expect("details");
        let fields: Vec<&str> = details["fields"]
            .as_array()
            .expect("fields")
            .iter()
            .map(|entry| entry["field"].as_str().expect("field"))
            .collect();
        for section in ["manualQa", "gateReview", "iteration", "criteriaCoverage"] {
            assert!(fields.contains(&section), "{section} in {fields:?}");
        }
    }

    #[test]
    fn defects_beyond_twenty_five_are_cut_and_marked_truncated() {
        // Given a gate with thirty malformed artifact entries.
        let entries: Vec<Value> = vec![json!(1); 30];
        let gate = json!({ "manualQa": { "artifactRefs": entries } });
        // When it is validated.
        let error = validate(Some(&gate), &context(Surface::Lazycodex)).expect_err("invalid");
        // Then 25 defects are listed and the cut is flagged.
        assert!(
            error
                .message
                .starts_with("quality gate rejected: 25+ defect"),
            "{}",
            error.message
        );
        let details = error.details.expect("details");
        assert_eq!(details["truncated"], true);
        assert_eq!(details["fields"].as_array().expect("fields").len(), 25);
    }

    #[test]
    fn the_template_has_the_whole_shape_but_fails_until_it_is_filled() {
        // Given the template of each surface.
        let lazycodex = template(Surface::Lazycodex, ".omo/evidence/ulw/s/G1/a1");
        let senpi = template(Surface::OmoSenpi, ".omo/evidence/ulw/s/G1/a1");
        // When the lazycodex template is validated.
        let error =
            validate(Some(&lazycodex), &context(Surface::Lazycodex)).expect_err("placeholders");
        // Then it is rejected for its placeholders, and the reviewer differs by surface.
        assert!(
            error.message.contains("is a placeholder"),
            "{}",
            error.message
        );
        assert_eq!(lazycodex["gateReview"]["by"], "main-session");
        assert_eq!(senpi["gateReview"]["by"], "category:deep");
        assert_eq!(
            lazycodex["manualQa"]["artifactRefs"][1]["path"],
            ".omo/evidence/ulw/s/G1/a1/data-diff.txt"
        );
    }
}
