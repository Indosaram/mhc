//! Port of `dynamic-prompt/handoff.ts`.
use super::PromptSurface;
use super::types::SharedSections;

pub const HANDOFF_LANGUAGE_RULE: &str = "Labels Ask, wanted, For you, Now, Next: exactly as written. Everything else (routing line, slot contents, todo labels, reply) in user's language (named in their instructions, else the one they write in); Now/Next repeat todo labels verbatim.";

pub const FULL_HANDOFF_LANGUAGE_RULE: &str = "Keep the labels Ask, wanted, For you, Now, and Next exactly as written; write everything else - the routing line, slot contents, todo labels, and the reply itself - in the user's language (the one their instructions name, else the one they write in), with Now and Next repeating the todo labels verbatim.";

/// The app surface has no routing line, so its language rule drops that clause; kept as the same
/// derivation upstream uses so the two rules cannot drift apart.
fn app_handoff_language_rule() -> String {
    HANDOFF_LANGUAGE_RULE.replace("routing line, ", "")
}

fn full_app_handoff_language_rule() -> String {
    FULL_HANDOFF_LANGUAGE_RULE.replace("the routing line, ", "")
}

const HANDOFF_MOMENTS_TERMINAL: &str = "Handoff moments: multi-task todo list created (same message after routing line, or next one), each todo phase change, blocker or plan change, end of a turn that changed something. Routing line is not one; an answer stays an answer even after tool calls.";
const HANDOFF_MOMENTS_APP: &str = "Handoff moments: multi-task todo list created (same message or next one), each todo phase change, blocker or plan change, end of a turn that changed something. An answer stays an answer even after tool calls.";

const FULL_HANDOFF_MOMENTS_TERMINAL: &str = "A handoff is a multi-task todo list's creation (in the message that creates it, after the routing line, or the next one), each todo phase change, a blocker or plan change, and the end of a turn that changed something; the routing line is not one, and an answer stays an answer, even after tool calls.";
const FULL_HANDOFF_MOMENTS_APP: &str = "A handoff is a multi-task todo list's creation (in the message that creates it or the next one), each todo phase change, a blocker or plan change, and the end of a turn that changed something; an answer stays an answer, even after tool calls.";

pub const CHAT_REPLY_RULE: &str = "Each reply is posted as a chat message to the people in the conversation. Write the answer itself in their language, with no status block, todo labels, or progress ledger; the plan and its progress live in the todo tool only.";

/// `## Replies` section rendered in place of the handoff block on `chat`.
pub fn chat_replies_section() -> String {
    format!("## Replies\n\n{CHAT_REPLY_RULE}")
}

pub const CHAT_FINAL_MESSAGE: &str = "The final message is the answer itself";

/// The label half of the handoff language rule, for a block whose core states the reply language itself.
const HANDOFF_LABEL_RULE: &str = "Labels Ask, wanted, For you, Now, Next: exactly as written; Now/Next repeat todo labels verbatim.";
const FULL_HANDOFF_LABEL_RULE: &str = "Keep the labels Ask, wanted, For you, Now, and Next exactly as written, with Now and Next repeating the todo labels verbatim.";

/// `REPLY_LANGUAGE_RULE[terminalOrApp(surface)]`: the reply-language half, stated in a core's Style section so it
/// covers every reply (senpi#7113). Chat states the language in `CHAT_REPLY_RULE`.
pub fn reply_language_rule(surface: PromptSurface) -> &'static str {
    match surface {
        PromptSurface::Terminal | PromptSurface::Chat => {
            "Write every reply in the user's language (the one their instructions name, else the one they write in), the routing line, handoff slots, and todo labels included; only the handoff labels stay as written."
        }
        PromptSurface::App => {
            "Write every reply in the user's language (the one their instructions name, else the one they write in), handoff slots and todo labels included; only the handoff labels stay as written."
        }
    }
}

const ON_CHANGE_UPDATE_RULE: &str = "Between handoffs, write one line when a finding changes the picture or you launch something slow.";

/// How much the model reports between handoffs (`briefUpdatesBetweenHandoffs`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BriefUpdates {
    /// Work without narration.
    #[default]
    Quiet,
    /// One line after each tool wave that changes what the model knows. The Claude Fable 5.1 and 5.2 presets
    /// under-report during long tool chains by default (senpi#2681).
    EveryWave,
    /// One line only when a finding changes the picture or something slow starts (Claude Opus 5.6, senpi#9393).
    OnChange,
}

/// `HandoffSectionOptions`.
#[derive(Debug, Clone, Copy, Default)]
pub struct HandoffSectionOptions {
    /// The caller's core already states a text-only turn-end rule ("check your last paragraph"),
    /// so the block drops its own "a Next with nothing after it is a defect" clause instead of
    /// stating that rule twice.
    pub turn_end_rule_stated_elsewhere: bool,
    /// The caller's core states the reply language in its Style section (`reply_language_rule`), so the block keeps
    /// only the label half of its language rule.
    pub language_rule_stated_elsewhere: bool,
    pub brief_updates_between_handoffs: BriefUpdates,
    /// The app surface has no routing line, so the block stops referring to one; chat has no block at all.
    pub surface: PromptSurface,
    /// `full` renders the block as worded before the senpi#5335 diet (senpi#5665).
    pub shared_sections: SharedSections,
}

pub fn build_handoff_section(options: HandoffSectionOptions) -> String {
    let surface = options.surface;
    if surface == PromptSurface::Chat {
        return chat_replies_section();
    }
    if options.shared_sections == SharedSections::Full {
        return build_full_handoff_section(options);
    }
    let next_rule = if options.turn_end_rule_stated_elsewhere {
        "The named Next is executed in this same response with tool calls."
    } else {
        "The named Next is executed in this same response with tool calls; a Next with nothing after it is a defect."
    };
    let between_rule = match options.brief_updates_between_handoffs {
        BriefUpdates::EveryWave => {
            "Between handoffs: after each tool wave that changes what you know, one line of reply text - what you found, then `Now: [task]. Next: [task].`"
        }
        BriefUpdates::OnChange => ON_CHANGE_UPDATE_RULE,
        BriefUpdates::Quiet => "Between handoffs: work without narration.",
    };
    let (moment, language_rule) = if surface == PromptSurface::App {
        (HANDOFF_MOMENTS_APP, app_handoff_language_rule())
    } else {
        (HANDOFF_MOMENTS_TERMINAL, HANDOFF_LANGUAGE_RULE.to_owned())
    };
    let language_rule = if options.language_rule_stated_elsewhere {
        HANDOFF_LABEL_RULE.to_owned()
    } else {
        language_rule
    };
    format!(
        "## Handoff\n\n{moment} First weigh original ask + what user needs now; then one short block:\n\nAsk: [the user's original request] - wanted: [the outcome they asked for]. For you: [what they need to know now - ledger N/M done, findings, blockers]. Now: [the todo task in progress]. Next: [the next open task].\n\n{language_rule} {next_rule} {between_rule}"
    )
}

fn build_full_handoff_section(options: HandoffSectionOptions) -> String {
    let surface = options.surface;
    let next_rule = if options.turn_end_rule_stated_elsewhere {
        "The Next you name is executed in this same response with tool calls."
    } else {
        "The Next you name is executed in this same response with tool calls; a Next with nothing after it is a defect."
    };
    let between_rule = match options.brief_updates_between_handoffs {
        BriefUpdates::EveryWave => {
            "Between handoffs, after each tool wave that changes what you know, write one line of reply text: what you found, then `Now: [task]. Next: [task].`"
        }
        BriefUpdates::OnChange => ON_CHANGE_UPDATE_RULE,
        BriefUpdates::Quiet => "Between handoffs, work without narration.",
    };
    let (moment, language_rule) = if surface == PromptSurface::App {
        (FULL_HANDOFF_MOMENTS_APP, full_app_handoff_language_rule())
    } else {
        (
            FULL_HANDOFF_MOMENTS_TERMINAL,
            FULL_HANDOFF_LANGUAGE_RULE.to_owned(),
        )
    };
    let language_rule = if options.language_rule_stated_elsewhere {
        FULL_HANDOFF_LABEL_RULE.to_owned()
    } else {
        language_rule
    };
    format!(
        "## Handoff\n\n{moment} Before writing one, weigh what the user originally asked for and what they would want to know right now; then state it in one short block:\n\nAsk: [the user's original request] - wanted: [the outcome they asked for]. For you: [what they need to know now - ledger N/M done, findings, blockers]. Now: [the todo task in progress]. Next: [the next open task].\n\n{language_rule} {next_rule} {between_rule}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_rendering_respects_each_prompt_surface() {
        let terminal = build_handoff_section(HandoffSectionOptions {
            turn_end_rule_stated_elsewhere: true,
            ..Default::default()
        });
        let app = build_handoff_section(HandoffSectionOptions {
            turn_end_rule_stated_elsewhere: true,
            surface: PromptSurface::App,
            ..Default::default()
        });
        let chat = build_handoff_section(HandoffSectionOptions {
            surface: PromptSurface::Chat,
            ..Default::default()
        });
        assert!(terminal.contains("after routing line"));
        let full = build_handoff_section(HandoffSectionOptions {
            turn_end_rule_stated_elsewhere: true,
            shared_sections: SharedSections::Full,
            ..Default::default()
        });
        assert!(full.contains("after the routing line"));
        assert!(app.contains("Between handoffs"));
        assert!(!app.contains("routing line"));
        assert!(chat.starts_with("## Replies"));
        assert!(!chat.contains("Ask:"));
    }

    /// senpi#2681: only the preset that opts in gets the brief-update sentence, and it replaces
    /// the quiet-between-handoffs rule rather than joining it.
    #[test]
    fn brief_updates_between_handoffs_is_opt_in() {
        let quiet = build_handoff_section(HandoffSectionOptions::default());
        let brief = build_handoff_section(HandoffSectionOptions {
            brief_updates_between_handoffs: BriefUpdates::EveryWave,
            ..Default::default()
        });
        assert_ne!(quiet, brief);
        assert_eq!(brief.matches("Between handoffs").count(), 1);
        assert_eq!(quiet.matches("Between handoffs").count(), 1);
        assert!(!quiet.contains("Now: [task]. Next: [task]."));
        assert!(brief.contains("`Now: [task]. Next: [task].`"));
        let on_change = build_handoff_section(HandoffSectionOptions {
            brief_updates_between_handoffs: BriefUpdates::OnChange,
            ..Default::default()
        });
        assert_eq!(on_change.matches("Between handoffs").count(), 1);
        assert_ne!(on_change, brief);
        assert_ne!(on_change, quiet);
    }
}
