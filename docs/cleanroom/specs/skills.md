# Skill loader — MIT profile (Phase 3, step 3)

Status: spec for `crates/maho-skills`. Written from MIT sources only: the senpi skill loader that
is already ported into `maho-core` (`skills.rs`, `skill_discovery.rs`, `resource_loader.rs`,
`package_manager.rs`, `skill_invocation.rs`), oh-my-pi @ f59bbac `docs/skills.md`,
`packages/coding-agent/src/internal-urls/skill-protocol.ts`,
`internal-urls/filesystem-resource.ts` (`validateRelativePath`),
`prompts/skills/user-invocation.md`, and the public Agent Skills format (`SKILL.md` with YAML
front matter `name`, `description`). No SUL source was used: no file under `crates/omo/**` was
opened for this spec. D5 reconstructs the user-visible gap (`/ulw-execute` refused while
`/skill:ulw-execute` works) from this repository's own refusal and expansion code, and the census
row `components/maho-omo-skill-commands` marks that the MIT rewrite stands in for the deleted
component without porting it.

## 1. What already exists (reused, not re-implemented)

The MIT profile already links the senpi port in `maho-core`, which provides, for every build:

- Skill discovery: `SKILL.md` directories and loose `.md` files under the user skill root
  (`<agent dir>/skills`), `~/.agents/skills`, and for a trusted project the project skill root
  (`.omo/skills`) and every ancestor `.agents/skills` up to the repository root (plus the legacy
  `.pi/skills`), settings `skills` paths, installed packages,
  `--skill <path>` (repeatable) and `--no-skills`.
- Front matter parsing and validation (`name` ≤ 64 chars of `a-z0-9-`, no leading/trailing or
  doubled hyphen; `description` required, ≤ 1024 chars; `disable-model-invocation`), diagnostics
  for invalid skills and name collisions (first loaded wins).
- The prompt listing (`<available_skills>` with name, description and location; skills with
  `disable-model-invocation` are omitted) and the `/skill:<name> [args]` expansion in user input.
- Extension-contributed skill paths through the `resources_discover` event.

`maho-skills` adds only what the MIT profile lacks after the omo glue was compiled out.

## 2. Bundled skill root

- The bundled root is, in order: the `MAHO_SKILLS_ROOT` environment variable when it is set,
  non-empty and an existing directory; else the `skills` directory beside the running executable
  when it exists; else none.
- When a bundled root exists, `maho-skills` contributes it from `resources_discover` as one skill
  path. It therefore has the lowest precedence: a user, project, settings or `--skill` skill with
  the same name wins (the loader's collision rule), and the bundled copy is reported as a
  collision diagnostic.
- `--no-skills` keeps its meaning (the loader drops discovered paths); `maho-skills` does not
  override it.
- The app server's `skills/list` includes the bundled root as an extra path in the MIT profile.
- Staging the MIT skill set beside the binary is packaging work (Phase 4); the loader works with
  any directory laid out as `<root>/<name>/SKILL.md`.

## 3. Disabled skills

- The denylist is `maho_config::collect_disabled_skills(layers, native, profile)` over the
  layered `omo.jsonc` files for the session cwd (config.md §9: union across layers, trimmed,
  first-seen order). It is read when the extension registers and again at each
  `before_agent_start` (so a hot-reloaded config applies on the next turn).
- A disabled skill:
  - is removed from the system prompt's `<available_skills>` listing (the whole `<skill>` entry
    whose `<name>` matches; the rest of the prompt is unchanged byte for byte; when no entry is
    left, the listing block stays as the loader wrote it minus the entries);
  - cannot be loaded with the `skill` tool (error result naming it as disabled);
  - shows as `disabled` in `/skill`.
- `/skill:<name>` typed by the user is not blocked (an explicit user request).

## 4. `skill` tool

Name `skill`, label `Skill`. Parameters:

| field | type | meaning |
| --- | --- | --- |
| `name` | string, required | skill name, optionally followed by `/<relative path>` inside the skill directory |
| `arguments` | string, optional | extra instructions appended after the skill body |

Behaviour:

1. The session's loaded skills are read live from the extension context (the same list the
   prompt uses). Lookup is by exact name on the part before the first `/`.
2. Unknown name → error result `Unknown skill: <name>` plus `Available: a, b, c` (or `none`),
   listing only skills that are neither disabled nor `disable-model-invocation`.
3. Disabled (§3) → error result `Skill "<name>" is disabled by configuration (disabled_skills).`
   `disable-model-invocation` → error result saying the skill can only be invoked by the user.
4. With only a name: the result is the skill file with its front matter removed, wrapped as

   ```
   <skill name="NAME" location="/abs/path/SKILL.md">
   References are relative to /abs/skill/dir.

   BODY
   </skill>
   ```

   followed, when `arguments` is non-empty, by a blank line and `User: ARGUMENTS`. (The wrapper is
   the format the senpi port already uses for skill invocations, so the model sees one format.)
5. With `name/<path>`: the path must be relative and contain no `..` segment (error
   `Path traversal (..) is not allowed in skill paths` / `Absolute paths are not allowed in skill
   paths`); after canonicalisation it must stay inside the skill directory (error
   `Path resolves outside the skill directory`). A file is returned as plain text with a first
   line `[<skill>/<path>]`; a directory returns a sorted listing (directories with a trailing
   `/`); a missing path is an error. Files over 256 KiB are refused with an error naming the size.
6. Details carry `{name, path, baseDir}`.
7. The tool definition's prompt guideline says: load a skill with the `skill` tool whenever its
   description matches the task; its relative paths resolve against the skill directory.

## 5. `/skill` command

- `/skill` (no argument): lists every loaded skill, one line each: name, scope (`user`,
  `project`, `path`, `bundled` when its file lies under the bundled root, or the source string),
  status flags (`disabled`, `user-only` for `disable-model-invocation`), then the location. When
  there are none: `No skills loaded.`
- `/skill <name>`: shows that skill's description, location, directory, status, and how to run it
  (`/skill:<name> [instructions]`). Unknown names list the available ones.
- Output goes through the UI notification channel (info level).

## 6. Mounting

- `maho-cli` mounts the extension as `<builtin:skills>` in the MIT profile only, after the other
  MIT extensions. The default (`omo`) build links the crate but does not mount it.

## 7. Tests (written from this spec)

1. Bundled root: env var wins over the executable sibling; a missing/empty value falls through;
   no directory → none.
2. `resources_discover` returns the bundled root once, nothing without one.
3. Disabled filtering removes exactly the named `<skill>` entries from a prompt produced by
   `maho_core::skills::format_skills_for_prompt` and keeps every other byte.
4. `skill` tool: loads a body without front matter in the wrapper; appends `User:` arguments;
   unknown/disabled/user-only errors; relative file read; directory listing; `..`, absolute and
   symlink-escape paths refused.
5. `/skill` listing and detail text.
6. `collect_disabled_skills` integration: user + project `omo.jsonc` union.

---

## Delta (omo v5.1.52, 2026-10-30)

### D1. Validated bundled-root override

§2's first rule is tightened. The override value (`MAHO_SKILLS_ROOT`; when that is unset or
empty, the launcher's legacy `OMO_BUNDLED_SKILLS_DIR` is read instead, and only the one value
read is validated) is valid only if it is non-empty, an **absolute** path, and a directory this
process can read and list (a file or missing path is invalid). An unset or empty value is simply
absent (no notice).

- Valid → it is the bundled root.
- Invalid → it is ignored, the executable-sibling fallback of §2 applies, and the problem is
  reported: one error log line and one error UI notification, each **at most once per process**
  per distinct message. The message names the variable, the value, the reason (`relative`, or
  the OS error name such as `ENOENT`, `EACCES`, `ENOTDIR`) and what a valid value must be.
  Consumers without a UI only log.
- An explicit directory handed in by code (an option) always wins over the environment and is
  not subject to the notice.

### D2. All bundled-skill consumers use the one resolver

The `/skill` command, the `skill` tool and `resources_discover` resolve the root through the same
function so the override and its once-only notice apply everywhere; the notice context (logger,
UI) is passed through each. A first-run setup step that points at a bundled tour skill uses the
same resolved root (onboarding has no such step in the MIT spec; nothing to do there until it does).

### D3. Tests

1. Relative value → ignored, sibling used, one log + one UI notice; calling again → no second one.
2. Value naming a file, a missing directory, an unreadable directory → ignored with the matching
   reason; readable absolute directory → used.
3. Option + invalid env → option wins, no notice.
4. `/skill` and `skill` tool see the same root; the notice is shown once across both.
5. `MAHO_SKILLS_ROOT` empty and legacy variable set to a valid directory → legacy used;
   `MAHO_SKILLS_ROOT` invalid and legacy valid → notice for `MAHO_SKILLS_ROOT`, sibling used.

### D4. Mapping table

| census row | delta § | APPLIES/N-A | reason |
| --- | --- | --- | --- |
| omo-components-01 | D1 | APPLIES | env interface and notice are user-visible |
| omo-components-02 | D2 | APPLIES | /skill and tool must honour the same override; the onboarding half is N-A (no tour step in onboarding.md) |

Leak self-check:
- No fenced SUL code. - No paraphrase of SUL comments. - No constant tables. - Neutral names
  (`MAHO_SKILLS_ROOT`; the legacy env name is an interface fact). - No OmO-original features.

### D5. Bare `/name` as an alias for `/skill:name`

Why: senpi's prompt path resolves skills only through the `/skill:<name>` form
(`maho_core::skill_invocation::match_leading_invocation`), and `_rejectUnknownCommand`
(`crates/maho-core/src/unknown_command.rs`) refuses any other command-shaped first token. The
bundled skill names therefore exist only behind the `skill:` prefix, and typing the name the
skill's own description advertises (`Use when the user says ulw-execute ...`) is refused with
`Unknown command /ulw-execute.` A skill's advertised name must work as typed.

Rule. When an input's first non-whitespace token is `/name` and `name` is a loaded skill, the
input handler rewrites that one token to `/skill:name` and leaves every other byte alone. Text
that already starts with `/skill:` is not touched.

1. Token form: `/` followed by a name of `a-z0-9-` (`[a-z0-9][a-z0-9-]*`), ending at whitespace
   or end of input. A name takes no other characters, so `/foo=bar`, `/a/b` and `/a.b` are not
   tokens. A digit may start the name (a loaded skill name is still validated by the loader).
   Leading whitespace before the `/` is skipped: the session's own refusal trims the text before
   it matches (`command_shaped_name`), so `  /ulw-execute` is refused today and must be rewritten.
2. Arguments after the token are preserved byte for byte, including their whitespace, so
   `/ulw-execute plan-name --worktree /abs` becomes `/skill:ulw-execute` plus the same tail. Only
   the skipped leading whitespace is dropped from the rewritten text (the session's token scanner
   skips it anyway), so `  /ulw-execute p` becomes `/skill:ulw-execute p`.
3. It does not apply when:
   - the input source is an extension (an extension prompting the session owns its own text);
   - the text has no `/` after its leading whitespace, or the first token is not a name (ordinary
     prose, a path);
   - the token is already `/skill:<name>` or any other `:`-bearing command (`/hooks:reload`);
   - `name` is not a loaded skill;
   - `name` is a registered prompt template or extension command. Those are dispatched before the
     input handler runs, so the rewrite could never take effect, and an explicit command wins over
     an identically named skill (the same precedence `/skill` uses for its listing: the command
     keeps its name; the skill keeps working as `/skill:name`).
4. A name that is a loaded skill but refused by the loader-shared rules behaves exactly as
   `/skill:name` does, because the rewrite only changes the token and the existing expansion
   decides everything else: a disabled skill still expands (spec §3), and a duplicate or
   over-limit invocation keeps its existing diagnostic.
5. Skills are read from `ctx.get_system_prompt_options().skills`, the list `expand_input` reads,
   and command names from the session's command catalog through
   `ctx.runtime().session_actions()?.get_commands()`, filtered to drop the `skill:` entries (a skill
   must not shadow itself). When either is unavailable the handler leaves the input unchanged.
6. No notification is emitted on a rewrite: the tool call that follows is the evidence.

| census row | delta § | APPLIES/N-A | reason |
| --- | --- | --- | --- |
| components/maho-omo-skill-commands | D5 | APPLIES | the component's user-visible job (a bundled skill's advertised name resolves as a command) survives the SUL removal as this rewrite |

### D6. Tests

1. `/ulw-execute plan --worktree /abs` → `/skill:ulw-execute plan --worktree /abs`; the tail is
   byte-identical.
2. `/ulw-execute` alone → `/skill:ulw-execute`; trailing newline preserved.
3. Leading whitespace `  /x p` → `/skill:x p` (the refusal trims first, so this text is refused
   today); trailing newline and interior argument whitespace are preserved byte for byte.
4. `/skill:ulw-execute p` → unchanged (idempotent); `/hooks:reload` → unchanged.
5. Unknown name `/nope p` → unchanged, so the existing refusal still reports it.
6. Prose (`ulw-execute plan`, `see /ulw-execute`) → unchanged.
7. Shadowed name (a prompt template or extension command with the skill's name) → unchanged.
8. Digit-leading skill name (`/s3-check`) → rewritten.
9. Input source `Extension` → unchanged.
10. A disabled skill with a known name → rewritten (matching `/skill:<name>`), and expansion
    reports it exactly as the explicit form does.

Leak self-check:
- No SUL code or comment was read for this delta; the rule is derived from this crate's own
  `/skill:` grammar (`crates/maho-core/src/skill_invocation.rs`) and the refusal it must avoid
  (`crates/maho-core/src/unknown_command.rs`). - Names are the crate's own
  (`bare_skill_command`, `BareCommandOutcome`). - No constant tables from another project.
