//! `OMO_ULW_LOOP_STEER: {...}` directives typed into a prompt (owner decision Q2). A directive is
//! one of the names the ulw-loop skill documents (`OMO_ULW_LOOP_STEER`, `omo.ulw-loop.steer`,
//! `omo ulw-loop steer`, `ulw-loop steer`), a colon and a JSON proposal object, or an array of them
//! for an all-or-nothing batch.
//! The session hook passes the user's prompt to [`apply_prompt`]; the proposals then go through
//! the same validation and ledger recording as `mhc ulw-loop steer`, with the source fixed to
//! `user_prompt_submit` and a signature that keeps a retyped directive from applying twice.

use super::{apply, Item};
use crate::error::UlwResult;
use crate::model::now_rfc3339;
use crate::rules::collapse_ws;
use crate::store::{self, SessionPaths};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

/// The directive names a prompt may use: the canonical name and the aliases the skill promises.
pub const DIRECTIVE_NAMES: [&str; 4] = [
    "OMO_ULW_LOOP_STEER",
    "omo.ulw-loop.steer",
    "omo ulw-loop steer",
    "ulw-loop steer",
];
const SOURCE: &str = "user_prompt_submit";

/// A well-formed directive found in a prompt.
#[derive(Debug, Clone, PartialEq)]
pub struct Directive {
    /// The directive as typed: its name and its JSON.
    pub text: String,
    /// The proposals, with `source`, `directiveText` and `promptSignature` filled in.
    pub proposals: Vec<Value>,
    /// True when the JSON was an array.
    pub batch: bool,
}

/// A directive name that is not followed by usable JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct Malformed {
    pub text: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scan {
    pub directives: Vec<Directive>,
    pub malformed: Vec<Malformed>,
}

fn signature(text: &str, index: Option<usize>) -> String {
    let mut seed = collapse_ws(text);
    if let Some(index) = index {
        seed.push_str(&format!("#{index}"));
    }
    format!("{:x}", Sha256::digest(seed.as_bytes()))
}

fn stamp(value: Value, text: &str, index: Option<usize>) -> Value {
    let Value::Object(mut object) = value else {
        return value;
    };
    object.insert("source".to_owned(), json!(SOURCE));
    object.insert("directiveText".to_owned(), json!(text));
    object.insert("promptSignature".to_owned(), json!(signature(text, index)));
    Value::Object(object)
}

/// Finds every directive in `prompt`; names without usable JSON are reported as malformed.
pub fn scan(prompt: &str) -> Scan {
    let mut scan = Scan::default();
    let mut cursor = 0;
    while let Some((start, name)) = next_name(prompt, cursor) {
        let after_name = start + name.len();
        cursor = after_name;
        let Some(body) = prompt[after_name..].trim_start().strip_prefix(':') else {
            continue;
        };
        let body = body.trim_start();
        if !(body.starts_with('{') || body.starts_with('[')) {
            scan.malformed.push(Malformed {
                text: format!("{name}:"),
                reason: "a JSON object or array must follow the colon".to_owned(),
            });
            continue;
        }
        let mut stream = serde_json::Deserializer::from_str(body).into_iter::<Value>();
        match stream.next() {
            Some(Ok(value)) => {
                let consumed = stream.byte_offset();
                let text = format!("{name}: {}", body[..consumed].trim());
                cursor = prompt.len() - body.len() + consumed;
                let (proposals, batch) = match value {
                    Value::Array(items) => (
                        items
                            .into_iter()
                            .enumerate()
                            .map(|(index, item)| stamp(item, &text, Some(index)))
                            .collect(),
                        true,
                    ),
                    single => (vec![stamp(single, &text, None)], false),
                };
                scan.directives.push(Directive {
                    text,
                    proposals,
                    batch,
                });
            }
            Some(Err(error)) => scan.malformed.push(Malformed {
                text: format!("{name}: {}", body.chars().take(80).collect::<String>()),
                reason: format!("the JSON could not be parsed: {error}"),
            }),
            None => scan.malformed.push(Malformed {
                text: format!("{name}:"),
                reason: "no JSON followed the colon".to_owned(),
            }),
        }
    }
    scan
}

/// The earliest directive name at or after `from`; on equal starts the longer name wins, so
/// `omo ulw-loop steer` is never read as its `ulw-loop steer` tail.
fn next_name(prompt: &str, from: usize) -> Option<(usize, &'static str)> {
    DIRECTIVE_NAMES
        .iter()
        .filter_map(|name| prompt[from..].find(name).map(|found| (from + found, *name)))
        .min_by_key(|(start, name)| (*start, std::cmp::Reverse(name.len())))
}

/// What one directive of a prompt did.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub directive_text: String,
    pub accepted: bool,
    pub deduped: bool,
    pub rejected_reasons: Vec<String>,
}

/// Applies every directive in `prompt` to the session's plan, one revision per directive. A prompt
/// without directives touches nothing; a missing plan is `ULW_LOOP_PLAN_MISSING`.
pub fn apply_prompt(paths: &SessionPaths, prompt: &str, wait: Duration) -> UlwResult<Vec<Report>> {
    let found = scan(prompt);
    let mut reports: Vec<Report> = found
        .malformed
        .iter()
        .map(|malformed| Report {
            directive_text: malformed.text.clone(),
            accepted: false,
            deduped: false,
            rejected_reasons: vec![malformed.reason.clone()],
        })
        .collect();
    for directive in &found.directives {
        let mut items = Vec::with_capacity(directive.proposals.len());
        let mut invalid: Option<String> = None;
        for proposal in &directive.proposals {
            match Item::from_value(proposal.clone()) {
                Ok(item) => items.push(item),
                Err(reason) => {
                    invalid = Some(reason);
                    break;
                }
            }
        }
        if let Some(reason) = invalid {
            reports.push(Report {
                directive_text: directive.text.clone(),
                accepted: false,
                deduped: false,
                rejected_reasons: vec![format!("a proposal is not valid: {reason}")],
            });
            continue;
        }
        let now = now_rfc3339();
        let mutation = store::mutate(paths, wait, |plan, ledger| {
            let mut applied = apply(plan, ledger, &items, directive.batch, &now)?;
            let entries = std::mem::take(&mut applied.entries);
            Ok((applied, entries))
        })?;
        let applied = mutation.value;
        reports.push(Report {
            directive_text: directive.text.clone(),
            accepted: applied.accepted,
            deduped: applied.results.iter().all(|result| result.deduped),
            rejected_reasons: applied.rejected_lines(),
        });
    }
    Ok(reports)
}
