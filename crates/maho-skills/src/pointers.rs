//! Skill pointers (`docs/cleanroom/specs/ulw-loop-and-continuation.md` §7): when the user's own
//! prompt mentions `ulw plan`, `ulw loop` or `ulw research`, a short hidden hint says where that
//! skill's `SKILL.md` is and to load it if the user is asking to run it.

use crate::extension::SkillsExtension;
use maho_core::reserved_keywords::{ReservedKeyword, find_reserved_keyword_spans};
use maho_ext_api::{
    CustomMessage, EventKind, EventResult, Extension, ExtensionApi, ExtensionHandler, FlagType,
    InputEventResult, InputSource, SendMessageOptions, ToolContent,
};
use maho_ultrawork::switches::component_disabled;
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

pub const DISABLE_FLAG: &str = "skill-pointers-disabled";
pub const LEGACY_DISABLE_FLAG: &str = "omo-senpi-skill-pointers-disabled";
pub const PLAN_POINTER_TYPE: &str = "omo-ulw-plan:skill-pointer";
pub const LOOP_POINTER_TYPE: &str = "omo-ulw-loop:skill-pointer";
pub const RESEARCH_POINTER_TYPE: &str = "omo-ulw-research:skill-pointer";
pub const BROWSER_POINTER_TYPE: &str = "omo-browser:skill-pointer";
pub const ULTIMATE_BROWSING_POINTER_TYPE: &str = "omo-ultimate-browsing:skill-pointer";

const LOOP_SUBCOMMANDS: [&str; 9] = [
    "create-goals",
    "status",
    "complete-goals",
    "checkpoint",
    "steer",
    "add-goal",
    "criteria",
    "record-evidence",
    "record-review-blockers",
];

/// One hidden hint to deliver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointerBlock {
    pub custom_type: &'static str,
    pub text: String,
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|error| panic!("pointer pattern {pattern}: {error}"))
}

static LEADING_MARKERS: LazyLock<Regex> =
    LazyLock::new(|| re(r"^\s*(?:\[(?:Image|Pasted text)[^\]]*\]\s*)*"));
static SLASH_FORM: LazyLock<Regex> = LazyLock::new(|| re(r"^/(?:skill:)?ulw-research(?:\s|$)"));
static VERB_FORM: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)^(?:please\s+|now\s+)?(?:run|start|launch|begin|kick\s+off|do|use|invoke|execute|fire\s+up|go\s+with)\s+(?:an?\s+|the\s+)?ulw[\s-]*research\b",
    )
});
static VERB_FOLLOWER: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)^(?:$|[\s]*[.,;:!)\]]|\s+(?:on|for|about|into|to|of|regarding|over|around|across|against|with|now|please|in|so)\b|\s*[\p{Hangul}])",
    )
});
static KOREAN_FORM: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)^ulw[\s-]*research\s*(?:으로|로|를|을)?\s*(?:실행|돌려|돌리|시작|진행|해\s*줘|해줘|해)",
    )
});

fn after_markers(text: &str) -> &str {
    LEADING_MARKERS
        .find(text)
        .map_or(text, |found| &text[found.end()..])
}

/// True when the prompt orders a research run in its own words (spec §7.1 binding form).
pub fn is_binding_research(text: &str) -> bool {
    let body = after_markers(text);
    let matched_end = if let Some(found) = SLASH_FORM.find(body) {
        Some(found.end())
    } else if let Some(found) = VERB_FORM.find(body) {
        VERB_FOLLOWER
            .is_match(&body[found.end()..])
            .then_some(found.end())
    } else {
        KOREAN_FORM.find(body).map(|found| found.end())
    };
    matched_end.is_some_and(|end| !body[end..].contains(['?', '\u{FF1F}']))
}

fn already_loaded(text: &str, skill: &str) -> bool {
    let lower = text.to_lowercase();
    lower.trim_start().starts_with(&format!("/skill:{skill}"))
        || lower.contains(&format!("<skill name=\"{skill}\""))
}

fn ships(root: Option<&Path>, skill: &str) -> bool {
    match root {
        Some(root) if std::fs::read_dir(root).is_ok() => {
            root.join(skill).join("SKILL.md").is_file()
        }
        _ => true,
    }
}

fn skill_file(root: Option<&Path>, skill: &str) -> String {
    root.map_or_else(
        || format!("the bundled skills root's {skill}/SKILL.md"),
        |root| root.join(skill).join("SKILL.md").display().to_string(),
    )
}

const IGNORE_CLAUSE: &str = "If the skill is only being discussed, quoted, or relayed from another session, ignore this hint.";

fn plain_pointer(tag: &str, skill: &str, purpose: &str, root: Option<&Path>) -> String {
    format!(
        "<{tag}>\nThe user's message mentions the {skill} skill ({purpose}). If they are asking to run it, load {} (with the skill tool or the read tool) and follow it. {IGNORE_CLAUSE}\n</{tag}>",
        skill_file(root, skill)
    )
}

fn loop_pointer(root: Option<&Path>, state_dir: &str) -> String {
    format!(
        "<omo-ulw-loop-pointer>\nThe user's message mentions the ulw-loop skill (a goal-driven ultrawork loop where every step is bound to evidence). If they are asking to run it, load {} (with the skill tool or the read tool) and follow it. Drive every operation with `mhc ulw-loop <subcommand> --json`; the subcommands are {}. There is no SDK or tool to import. This session's bash exports PI_SESSION_ID, so the CLI works on this session's plan, which lives in {state_dir}. {IGNORE_CLAUSE}\n</omo-ulw-loop-pointer>",
        skill_file(root, "ulw-loop"),
        LOOP_SUBCOMMANDS.join(", "),
    )
}

fn research_mode(root: Option<&Path>) -> String {
    format!(
        "<omo-ulw-research-mode>\nThe user invoked the ulw-research skill in their own words, so this turn runs in that mode; this is binding. Before any other tool call, read {} in full, then follow it.\n</omo-ulw-research-mode>",
        skill_file(root, "ulw-research")
    )
}

fn companion_pointer(tag: &str, skill: &str, root: Option<&Path>, binding: bool) -> String {
    let when = if skill == "browser" {
        format!(
            "Read {} only when that triage says `External: yes` and `Collection: browser`; then arm the web lanes with `load_skills: [\"browser\"]` and name that path in the member briefs.",
            skill_file(root, "browser")
        )
    } else {
        format!(
            "Read {} only for lanes that must reach hosts the user's own browser cannot open.",
            skill_file(root, skill)
        )
    };
    let ignore = if binding { "" } else { IGNORE_CLAUSE };
    format!(
        "<{tag}>\nCompanion of ulw-research: do not read the {skill} skill up front. Read the ulw-research skill first and write its triage line. {when} Never read it for local-only, codebase-only or search-only research. {ignore}\n</{tag}>"
    )
}

/// The hints for `text`. `root` is the bundled skill root (`None` when unknown); `state_dir` is the
/// session's ulw-loop state directory as the loop pointer names it.
pub fn pointer_blocks(text: &str, root: Option<&Path>, state_dir: &str) -> Vec<PointerBlock> {
    let mut found: Vec<ReservedKeyword> = Vec::new();
    for span in find_reserved_keyword_spans(text) {
        if matches!(
            span.keyword,
            ReservedKeyword::UlwPlan | ReservedKeyword::UlwLoop | ReservedKeyword::UlwResearch
        ) && !found.contains(&span.keyword)
        {
            found.push(span.keyword);
        }
    }
    let mut blocks = Vec::new();
    for keyword in found {
        let skill = keyword.as_str();
        if already_loaded(text, skill) || !ships(root, skill) {
            continue;
        }
        match keyword {
            ReservedKeyword::UlwPlan => blocks.push(PointerBlock {
                custom_type: PLAN_POINTER_TYPE,
                text: plain_pointer(
                    "omo-ulw-plan-pointer",
                    skill,
                    "explore first, then write one decision-complete work plan",
                    root,
                ),
            }),
            ReservedKeyword::UlwLoop => blocks.push(PointerBlock {
                custom_type: LOOP_POINTER_TYPE,
                text: loop_pointer(root, state_dir),
            }),
            ReservedKeyword::UlwResearch => {
                let binding = is_binding_research(text);
                blocks.push(PointerBlock {
                    custom_type: RESEARCH_POINTER_TYPE,
                    text: if binding {
                        research_mode(root)
                    } else {
                        plain_pointer(
                            "omo-ulw-research-pointer",
                            skill,
                            "team-first research run to saturation",
                            root,
                        )
                    },
                });
                for (custom_type, tag, companion) in [
                    (BROWSER_POINTER_TYPE, "omo-browser-pointer", "browser"),
                    (
                        ULTIMATE_BROWSING_POINTER_TYPE,
                        "omo-ultimate-browsing-pointer",
                        "ultimate-browsing",
                    ),
                ] {
                    if ships(root, companion) {
                        blocks.push(PointerBlock {
                            custom_type,
                            text: companion_pointer(tag, companion, root, binding),
                        });
                    }
                }
            }
            ReservedKeyword::Ultrawork | ReservedKeyword::MassUlw => {}
        }
    }
    blocks
}

fn delegated(role: Option<&str>, delegated_child: bool) -> bool {
    role.is_some_and(|role| !role.is_empty()) || delegated_child
}

/// A steer's text with every block appended, one per line.
pub fn steer_text(text: &str, blocks: Vec<PointerBlock>) -> String {
    let mut parts = vec![text.to_owned()];
    parts.extend(blocks.into_iter().map(|block| block.text));
    parts.join("\n")
}

/// The pointer hook (factory `skill-pointers`).
#[derive(Clone, Debug)]
pub struct SkillPointerExtension {
    /// Resolves the bundled root exactly as the skills extension does.
    pub skills: SkillsExtension,
    /// The process is a delegated child (the keyword engine's rule,
    /// [`maho_ultrawork::switches::delegated_child`]); such a session gets no pointers.
    delegated_child: bool,
}

impl Default for SkillPointerExtension {
    fn default() -> Self {
        Self {
            skills: SkillsExtension::default(),
            delegated_child: maho_ultrawork::switches::process_is_delegated_child(),
        }
    }
}

impl SkillPointerExtension {
    pub fn from_env() -> Self {
        Self::default()
    }

    /// Decides delegation from `get` instead of this process's environment.
    #[must_use]
    pub fn with_environment(mut self, get: impl Fn(&str) -> Option<String>) -> Self {
        self.delegated_child = maho_ultrawork::switches::delegated_child(get);
        self
    }
}

fn state_dir_for(session_id: &str) -> String {
    let name = maho_ulw_loop::scope::normalize_session_id(session_id)
        .unwrap_or_else(|| "<session id>".to_owned());
    format!(".omo/ulw-loop/{name}/")
}

impl Extension for SkillPointerExtension {
    fn register(&self, api: &mut ExtensionApi) {
        api.register_flag(
            DISABLE_FLAG,
            FlagType::Boolean {
                default: Some(false),
            },
            Some("Stop adding skill location hints for ulw plan / ulw loop / ulw research".into()),
        );
        let runtime = api.runtime.clone();
        let off =
            Arc::new(move || component_disabled(&runtime, &[DISABLE_FLAG, LEGACY_DISABLE_FLAG]));
        let role = api.profile.session_context.get("role").cloned();
        if off() || delegated(role.as_deref(), self.delegated_child) {
            return;
        }
        let sender = Arc::new(ExtensionApi::new(
            api.registered.clone(),
            api.profile.clone(),
            api.events.clone(),
            api.runtime.clone(),
        ));
        let this = self.clone();
        let on_input: ExtensionHandler = Arc::new(move |event, ctx| {
            let (this, off, sender) = (this.clone(), Arc::clone(&off), Arc::clone(&sender));
            Box::pin(async move {
                let maho_ext_api::ExtensionEvent::Input(input) = event else {
                    return Ok(EventResult::None);
                };
                if input.source == InputSource::Extension || input.text.is_empty() || off() {
                    return Ok(EventResult::Input(InputEventResult::Continue));
                }
                let root: Option<PathBuf> = this.skills.root_for(ctx);
                let state_dir = state_dir_for(ctx.session_manager.session_id());
                let blocks = pointer_blocks(&input.text, root.as_deref(), &state_dir);
                if blocks.is_empty() {
                    return Ok(EventResult::Input(InputEventResult::Continue));
                }
                if input.streaming_behavior.is_some() {
                    return Ok(EventResult::Input(InputEventResult::Transform {
                        text: steer_text(&input.text, blocks),
                        images: input.images.clone(),
                    }));
                }
                for block in blocks {
                    let sent = sender.send_message(
                        CustomMessage {
                            custom_type: block.custom_type.into(),
                            content: vec![ToolContent::text(block.text)],
                            display: false,
                            details: None,
                        },
                        SendMessageOptions {
                            trigger_turn: false,
                            deliver_as: None,
                        },
                    );
                    if let Err(error) = sent {
                        let message = format!(
                            "skill pointer {} was not delivered: {error:?}",
                            block.custom_type
                        );
                        match &ctx.logger {
                            Some(logger) => logger.warn(&message, None),
                            None => maho_ext_api::diagnostic(&message),
                        }
                    }
                }
                Ok(EventResult::Input(InputEventResult::Continue))
            })
        });
        api.on(EventKind::Input, on_input);
    }
}
