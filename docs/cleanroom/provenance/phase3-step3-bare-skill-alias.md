# Phase 3 step 3 follow-up — bare `/name` alias for `/skill:name`

Spec: `docs/cleanroom/specs/skills.md` D5, tests D6.

## Inputs
- This repository's own MIT sources: `crates/maho-core/src/skill_invocation.rs` (the `/skill:<name>`
  grammar the alias must produce) and `crates/maho-core/src/unknown_command.rs` (the refusal the
  alias must avoid), `crates/maho-core/src/agent_session.rs` (`expand_input`,
  `command_catalog`, `run_input_handlers`), `crates/maho-ext-api/src/types.rs` (the `input` event,
  `InputEventResult::Transform`, `get_commands`, `BuildSystemPromptOptions::skills`).
- `docs/cleanroom/specs/skills.md` §3 (disabled skills: an explicit `/skill:<name>` by the user is
  not blocked), §5, D1–D4.
- Runtime observation on the installed build: a bundled skill (`skills/ulw-execute/SKILL.md`,
  staged by `tools/package-native.mjs`) advertises its bare name, and a bare `/ulw-execute` prompt
  is refused by the session with `Unknown command /ulw-execute.` The `/skill:ulw-execute`
  namespaced form works.

No SUL path, `crates/omo/**`, `assets/omo*`, `.omo/`, or omo-gated maho-cli module was opened. The
OmO `skill-commands` / `bare-skill-command` component was not read: the rule here is derived from
the two files above and is deliberately narrower (see Decisions).

## Decisions
- The rewrite is an `input`-event handler in `maho-skills`, not a change to
  `maho_core::agent_session::expand_input`. `maho-core` is a file-for-file port of senpi, whose
  prompt path has no such rewrite; `maho-skills` is defined as "what the MIT profile lacks after
  the omo glue was compiled out" (spec §1, `PROVENANCE.md`). Placing it in core would have made the
  port diverge for a user-facing convenience.
- Placement is also forced mechanically: the handler must see `disabled_skills`' sibling data and
  the command catalog, and `maho-skills` already depends on `maho-config` while `maho-core` does
  not. No dependency cycle is added (`maho-skills` depends on `maho-ext-api` + `maho-config`
  at run time, on `maho-core` only in tests).
- No denylist check in the rewrite. §3 exempts an explicit user `/skill:<name>` from
  `disabled_skills`, and the alias must be indistinguishable from the form it rewrites to;
  blocking it would make `/ulw-execute` behave differently from `/skill:ulw-execute`.
- No `disable_model_invocation` check: that flag hides a skill from the model's listing, not from
  a user who typed its name, and the `/skill:<name>` path ignores it too.
- Shadowing is resolved against the session's command catalog
  (`runtime.session_actions()?.get_commands()`, the `skill:` entries filtered out) and against
  `ctx.get_system_prompt_options().skills`. Extension commands are dispatched before input
  handlers in both prompt entry points (`try_execute_extension_command` precedes
  `run_input_handlers`), and prompt templates expand after them inside `expand_input`, so a
  registered command would win regardless; keeping those names out of `Expand` makes the outcome
  explicit instead of leaving a template to expand silently over the alias. Leaving the name
  unchanged also keeps `ast-grep`'s registered extension command working while the bundled
  `ast-grep` skill stays reachable as `/skill:ast-grep`.
- One token is rewritten, never the rest of the text: arguments keep their exact bytes so a plan
  name or a flag with a path is not re-parsed.
- No notification on rewrite. A user-visible "rewrote your command" message would be noise; the
  invocation that follows is the evidence, and the refusal path already reports unknown names.

## Verification (local only)
- `cargo fmt --check`, `cargo clippy -p maho-skills --all-targets -- -D warnings`,
  `cargo nextest run -p maho-skills`, then `scripts/verify-local.sh` once on the merged tree.
- Behavioural check of the reported case: a locally built binary runs
  `/ulw-execute resume-handover-integrity` as the skill invocation instead of a refusal.
