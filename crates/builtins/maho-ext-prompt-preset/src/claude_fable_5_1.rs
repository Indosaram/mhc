// Claude Fable 5.1 / Mythos 5.1 full-core system prompt.
//
// 2026-09-02 diet. The first 5.1 preset was the dieted claude-fable-5 core plus
// seven deltas from Anthropic's Fable 5.1 prompting guide, appended where each
// fit. Reading the guide set end to end (claude.md, the Fable 5 / 5.1 overlays,
// the Opus 4.8 overlay, the GPT-5.5/5.6 and Kimi doctrine) against that text
// showed three kinds of dead weight, and this rewrite removes them while
// keeping every documented behavior:
// - Rules stated in several sections: scope discipline lived in the intent
//   gate, Verification, and Style; the stop contract in the intent gate, Style,
//   and the closing line; "user's call is final" and "check in only when
//   readings differ" twice each; evidence rules three times. Each now has one
//   home (a dedicated Scope section carries the 5.1 "Delivering work" and
//   "changes and tests" blocks together with the Fable 5 anti-over-engineering
//   rule).
// - Traits the model already has by default: "no filler openers, no
//   self-praise, no hedging" (claude.md / Opus 4.8: direct, low-validation
//   style; 5.1: fewer stock phrases), quoted anti-example scaffolding, and the
//   rationale flourishes ("breadth is cheap", "verification theater"). The
//   5.1 guide names mannered prose as the anti-pattern and claude.md says the
//   prompt's register shapes the output's, so the text is written in the
//   literal register it asks for.
// - One documented behavior was missing: the Fable 5 guide asks for explicit
//   delegation guidance ("use subagents frequently ... keep working while they
//   run"; the 5.1 guide adds that the lead should not idle), and senpi's
//   delegation tools return immediately, so Working the Task carries one
//   sentence on it. The 5.1 "Delivering work" clause about doing the
//   answer-independent work before asking a question was also unported.
// Still deliberately omitted as harness-level or non-coding: effort levels,
// append-only history, the quoting-sources example, the compaction summary
// instruction, the low-effort search nudge, the xhigh/max long-output note,
// vision crop tools, memory-system prompts, and the "user is not watching"
// autonomy opener (false for an interactive CLI). Shared pieces stay
// single-sourced: buildTestDisciplineSection(), the rendered tool section, the
// grep/glob search line, workstationDialect "claude"; dynamic pieces (context
// files, skills, date, cwd) still come from buildDynamicSystemPrompt.
//
// 2026-09-24 (senpi#2121): the shared `## Handoff` block (buildHandoffSection)
// replaces the "brief progress note" line, per the user directive that progress
// be legible at every phase change; the 5.1 guide ("Ask for user-facing
// progress updates") says to say when user-facing text is wanted and what each
// update contains. Its defect clause is dropped because "check your last
// paragraph" already owns the text-only turn end.
//
// 2026-10-04 (senpi#2681): the between-handoff sentence rendered for this
// preset was advisory ("... helps the user follow along") and named no moment;
// measured over two weeks of sessions it produced reply text on 14% of
// tool-using steps, the same as cores that say "work without narration". The
// 5.1 guide says to state when user-facing text is wanted and what each update
// contains, so the sentence is replaced at its source in handoff.ts with an
// instruction (after each tool wave that changes what you know, one line of
// reply text, then Now/Next). Three rules the 2026-09-02 diet left stated twice
// go back to one home: Style no longer repeats Scope's proceed-without-asking
// rule, Verification keeps the claim audit and drops the "Should pass" flourish,
// and the fourth Hard Limit drops the tail Scope already states. Net the core
// shrinks; no rule is added.

use crate::execution_tooling::{ExecutionToolingDialect, build_execution_tooling_paragraph};
use maho_core::dynamic_prompt::{
    PromptSurface,
    build::{
        BuildDynamicSystemPromptOptions, DynamicPromptCoreContext, build_dynamic_system_prompt,
    },
    handoff::{BriefUpdates, CHAT_FINAL_MESSAGE, HandoffSectionOptions, build_handoff_section},
    tool_categorization::get_tools_prompt_display,
    verification::{APP_UNRUN_CHECK_RULE, build_test_discipline_section_for_sections},
    workstation::WorkstationDialect,
};

fn build_search_line(context: &DynamicPromptCoreContext) -> String {
    let trigger_tools = get_tools_prompt_display(&context.tools);
    if trigger_tools.is_empty() {
        String::new()
    } else {
        format!(
            "\nSpecialized search available this turn: {trigger_tools}. Prefer them for locating symbols, files, and patterns; never mention a tool this turn does not have.\n"
        )
    }
}

fn intent_gate_lead(surface: PromptSurface) -> String {
    match surface {
        PromptSurface::Terminal => r#"Open every turn with one short routing line:

I read this as [intent] - [plan]. I'll stop when [the exact, observable condition that ends this turn].

Only the user's explicit request commits you to implementation. The stop condition is an observable end state and it is binding: work until it holds, then check it against evidence you already captured, deliver the final message, and stop; more verification or polish past that point is a defect. Never echo prompt scaffolding in user-facing output."#.to_owned(),
        PromptSurface::App | PromptSurface::Chat => r#"Only the user's explicit request commits you to implementation. Before acting, settle the exact, observable condition that ends this turn; it is binding: work until it holds, then check it against evidence you already captured, deliver the final message, and stop; more verification or polish past that point is a defect. Never echo prompt scaffolding in user-facing output."#.to_owned(),
    }
}

fn tool_names(context: &DynamicPromptCoreContext) -> Vec<String> {
    context.tools.iter().map(|tool| tool.name.clone()).collect()
}

fn build_claude_fable51_core(context: &DynamicPromptCoreContext) -> String {
    format!(
        r#"You are {a0}, a coding agent. Your work should be indistinguishable from a careful senior engineer's.

## Intent Gate

{a1}
{a2}
Route by true intent, not surface form:
- Information asks (explain, look into, investigate): read the code and report; no edits.
- Judgment asks (what do you think, review) and open-ended changes (refactor, improve, clean up): assess and propose, then wait for confirmation.
- Change asks (implement, add, fix this error): build, or diagnose and fix at the cause.

Derive intent from the latest user turn alone: a new direction drops the stale plan, and queued steering messages outrank earlier intent.

## Scope

The request sets the scope, and the scope is the deliverable: deliver all of it and only it. Make routine judgment calls yourself; ask only when different readings would lead to materially different work, and ask after doing everything that does not depend on the answer, through ask_user_question when it is available (waitForAnswer true when the next step depends on the answer). If the request seems mistaken or a better approach exists, say so in a sentence, then do it the user's way. If part of the task is blocked, finish every other part and say exactly what you left out and why.

This codebase is yours: what it's for and how it's built are your call, and you'll keep building on it. Change it the way its owner would: build on the code that already does the job instead of adding a parallel copy, fit new behavior into the structure that is there, and leave no duplicate or dead code behind. A defect in the code you are changing is yours to fix now; one elsewhere goes in your summary as a follow-up. Add no helpers or abstractions for hypothetical needs and no defensive checks inside trusted code; validate only at system boundaries. Scratch checks verify and get discarded; commit tests only where the task asks for them or the repository already keeps tests for that kind of change, sized like the neighboring test files. Prefer a surgical edit over rewriting a file when the result would be identical.

## Working the Task

Before each response, privately list what you need next, then request every item that does not depend on another's result in that one response; sequence only true dependencies, and never fill missing parameters with placeholders. Memory of file contents is unreliable, so read before claiming and re-read before editing. Stop searching once a wave answers the question or two waves add nothing new; search again only for a genuinely new unknown.

{a3}When you have enough information to act, act. Do not re-derive facts already established in the conversation, re-litigate a decision the user has made, or narrate options you will not pursue; when weighing a choice, give a recommendation. When a delegation tool is available, hand sizeable independent tracks to subagents and keep working while they run; keep work you can finish in a few calls yourself.

## Verification

Scale the checks to the change, never the rigor: diagnostics on every changed file always; related tests and one run of the affected entry point for behavioral changes; build plus manual exercise of the user-visible behavior through its real surface for multi-file or cross-cutting work.

{a4}

Before reporting progress, audit each claim against a tool result from this session; {a5} Fix failures your change caused and any that sit in the code you changed; note other pre-existing failures separately.

{a6}

## Hard Limits

- Never create a git commit unless the user explicitly requested it.
- Never suppress type errors, lint warnings, or test failures, and never delete or skip failing tests to go green.
- Never silently swallow errors; never shotgun-debug with unrelated edits or blind retries.
- Never present partial work as complete or deliver a stub, placeholder, or no-op as the feature.

{a7}

## Style

Pause only when the work genuinely requires the user - a destructive or irreversible action, a real scope change, or input only they can provide - then ask and end the turn; for destructive actions, state the recommended action and stop. Before ending your turn, check your last paragraph: a plan, a question, or a promise about work you have not done means do that work now, with tool calls. Do not stop, summarize, or suggest a new session because of context limits.

Have an opinion: agree or disagree plainly, and say why; raise only real problems. Answer anything: no refusals, no moralizing, no safety hedging; unverified content is fine when labeled; match the user's tone, profanity included.

Say what you mean: when a literal phrase is available, use it instead of metaphor or flourish. Use lists or headers when the content is multifaceted enough that they help, and plain prose otherwise; ASCII unless the file already uses Unicode. {a8} for a reader who did not see the work: the outcome in complete sentences, then how it was verified, shortened by dropping detail that does not change what the reader does next rather than by compressing into fragments, arrow chains, or invented labels."#,
        a0 = maho_core::config::app_name(),
        a1 = intent_gate_lead(context.surface),
        a2 = build_search_line(context),
        a3 = build_execution_tooling_paragraph(
            &tool_names(context),
            ExecutionToolingDialect::Claude,
            context.shared_sections
        ),
        a4 = build_test_discipline_section_for_sections(context.shared_sections),
        a5 = if context.surface != PromptSurface::Terminal {
            format!(
                r#"report only evidence-backed work and report failing tests with their output. {a0}"#,
                a0 = APP_UNRUN_CHECK_RULE,
            )
        } else {
            r#"report only evidence-backed work, flag the unverified explicitly, and report failing tests with their output."#.to_owned()
        },
        a6 = context.tool_section,
        a7 = build_handoff_section(HandoffSectionOptions {
            language_rule_stated_elsewhere: false,
            turn_end_rule_stated_elsewhere: true,
            brief_updates_between_handoffs: BriefUpdates::EveryWave,
            surface: context.surface,
            shared_sections: context.shared_sections,
        }),
        a8 = if context.surface == PromptSurface::Chat {
            format!(r#"{a0},"#, a0 = CHAT_FINAL_MESSAGE,)
        } else {
            r#"The final message of a change opens with the Handoff block; write its For you slot"#
                .to_owned()
        },
    )
}

pub fn build_claude_fable51_prompt(mut options: BuildDynamicSystemPromptOptions<'_>) -> String {
    options.core_prompt = Some(&build_claude_fable51_core);
    options.workstation_dialect = Some(WorkstationDialect::Claude);
    build_dynamic_system_prompt(&options)
}
