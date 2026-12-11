# Claude Code compatibility: commands, skills, plugin commands/skills/MCP (D6)

Scope: the things a Claude Code user already has on disk that mhc stopped loading when the
OmO aggregator was removed: Markdown slash commands, skill directories, and installed Claude Code
plugins (their commands, skills and MCP servers). Plugin *hooks* are already specified in
[claude-plugin-hooks.md](claude-plugin-hooks.md) and implemented in
`crates/builtins/maho-ext-hooks/src/claude_plugins.rs`; this spec reuses that discovery and adds
one finding about it (§10).

Out of scope here: installing/updating plugins (Claude Code owns its files, mhc only reads),
Claude Code *agents* (`agents/` directories; persona agents are a separate defect), OpenCode
command directories (the user dropped OpenCode support, see §12).

| Defect id | Section |
| --- | --- |
| D6 (B-audit 6, E-audit 10) — locations and plugin discovery reuse | §1 |
| D6 — user/project Markdown commands, naming, arguments | §2 |
| D6 — front matter keys and their effects (`description`, `argument-hint`, `model`, `agent`, `subtask`) | §3 |
| D6 — routing through the `task` tool | §4 |
| D6 — plugin commands | §5 |
| D6 — plugin skills (as commands and as a skill root) | §6 |
| D6 — `~/.claude/skills`, `<cwd>/.claude/skills` as skill roots | §7 |
| D6 — plugin MCP servers | §8 |
| D6 — Claude MCP config import default (partial coverage claimed by the audits) | §9 |
| D6 — related: plugin hooks compiled out of the `mhc` binary | §10 |
| D6 — trust rules for project-local files | §11 |
| D6 — precedence and conflicts with existing commands/skills/servers | §12 |
| D6 — items deliberately not restored | §13 |
| Tests and real-surface checks | §14 |

Suggested neutral internal names: module `claude_commands` (in `maho-skills`), mount name
`<builtin:claude-compat>`, record "claude command", "command source" (`user` | `project` |
`plugin`). Any other neutral name is fine.

## 0. Current state in HEAD (evidence)

- No Rust code loads `.claude/commands` or `.claude/skills`; the only hit is prompt text in
  `crates/builtins/maho-ext-anthropic-subscription/src/prompt_append.rs:85-86`.
- `crates/builtins/maho-ext-hooks/src/claude_plugins.rs` discovers installed plugins
  (`discover_plugins`, line 331) but only hooks are consumed from the result.
- Skill discovery in `maho-core` covers the agent dir, `~/.agents/skills`, and (trusted project)
  `.omo/skills` plus ancestor `.agents/skills` (`crates/maho-core/src/package_manager.rs:2824-2860`,
  `crates/maho-core/src/trust_manager.rs:274-302`). Extensions can add roots through the
  `resources_discover` event (`ResourcesDiscoverResult.skill_paths`,
  `crates/maho-ext-api/src/types.rs:1145`); `maho-skills` already does this for its bundled root
  (`crates/maho-skills/src/extension.rs:104-118`).
- `maho-ext-mcp` reads `~/.claude.json`, `<claude dir>/.mcp.json`, `<cwd>/.mcp.json`,
  `<cwd>/.claude/.mcp.json` but **only** when `settings.importConfigs` contains `"claude"`
  (`crates/builtins/maho-ext-mcp/src/config.rs:645-689`). Nothing sets that by default. Plugin
  `.mcp.json` files are not read at all.

## 1. Locations and plugin discovery (interface facts)

- Claude directory, home, settings path and plugin database: exactly as
  [claude-plugin-hooks.md §1](claude-plugin-hooks.md) (`CLAUDE_CONFIG_DIR` when set and non-empty,
  else `<home>/.claude`; `HOME`, then `USERPROFILE`, then platform home). Reuse
  `ClaudeLocations::from_process_env` (`claude_plugins.rs:31-53`) — do not write a second resolver.
- User commands: `<claude dir>/commands`. Project commands: `<cwd>/.claude/commands`.
- User skills: `<claude dir>/skills`. Project skills: `<cwd>/.claude/skills`.
- Installed plugins: the list returned by `claude_plugins::discover_plugins(&locations, cwd)`
  (enabled state, scope/projectPath filter, missing-install-path replacement, name derivation and
  problem records are already specified and tested there). Do not re-implement any of it.
- Per discovered plugin, relative to its resolved `install_path`:
  - commands directory `commands/`;
  - skills directory `skills/`;
  - MCP file `.mcp.json`.
  A component is present only when that path exists.
- Plugin root placeholder: the literal `${CLAUDE_PLUGIN_ROOT}` (constant
  `PLUGIN_ROOT_PLACEHOLDER`, `claude_plugins.rs:16`) is replaced by the plugin's absolute install
  directory wherever this spec says so. Reuse `substitute_plugin_root` (`claude_plugins.rs:410`)
  for JSON and a plain string replace for Markdown bodies.

Crate wiring: `maho-skills` gains a dependency on `maho-ext-hooks` (with
`default-features = false` is enough: `discover_plugins` is not behind the `claude-plugins`
feature) and `maho-ext-mcp` gains the same dependency. If that creates a dependency cycle, move
`ClaudeLocations`, `discover_plugins` and the helpers they need unchanged into the lowest crate
both can see (for example a `claude` module in `maho-ext-api`) and re-export them from
`maho-ext-hooks::claude_plugins` so existing callers and tests keep compiling.

## 2. User and project Markdown commands

### 2.1 Discovery

- Scan the user directory and (subject to §11) the project directory recursively.
- A command file is a regular file (or symlink to one) whose name ends in `.md`. Other files are
  ignored.
- Subdirectories are walked. A directory whose name starts with `.` is skipped, as are
  `node_modules`, `target`, `dist` and `build`. Symlinked directories are followed, but a
  directory whose canonical path was already visited in this scan is skipped (cycle guard).
- Command name: the path relative to the scanned directory, without the `.md` suffix, with path
  components joined by `/`. `review.md` → `review`; `git/commit.md` → `git/commit`. (This is the
  name scheme mhc used before the removal; see Open question 1.)
- A file that cannot be read or whose front matter cannot be parsed is skipped with one debug-log
  line naming the path; the rest still load. Missing directories are silent.
- Discovery runs when the session starts and again on every resource reload (`/reload`), both
  of which emit `resources_discover`. After a reload, commands whose files were removed are no
  longer offered (see Open question 2 if the extension API has no way to unregister).

### 2.2 Front matter and body

Front matter is an optional YAML block delimited by `---` lines at the very top. Use the same
front matter parser `maho-core` uses for prompt templates/skills. Keys read (interface facts,
Claude Code / OpenCode spellings): `description`, `argument-hint`, `model`, `agent`, `subtask`.
Unknown keys are ignored. Effects are in §3. The body is everything after the front matter,
trimmed of leading/trailing whitespace.

### 2.3 Invocation and argument substitution

`/name rest-of-line` runs the command with `rest-of-line` as its argument string.

- Placeholders in the body are substituted with the existing prompt-template substitution in
  `crates/maho-core/src/prompt_templates.rs` (`parse_command_args` + `substitute_args`), so
  `$ARGUMENTS`, `$@`, `$1`…`$N` and the other forms that function supports behave exactly as for
  prompt templates. `$ARGUMENTS` therefore becomes the parsed arguments joined by single spaces.
- If the body contains no placeholder and the argument string is non-empty after trimming, the
  argument string is appended after the body, separated by a blank line and preceded by a short
  label of your own wording that marks it as the user's request. If there are no arguments,
  nothing is appended.
- `${CLAUDE_PLUGIN_ROOT}` substitution applies only to plugin commands (§5).
- Unless §4 applies, the resulting text is sent as a user message of the current session
  (`ExtensionApi::send_user_message`, `crates/maho-ext-api/src/types.rs:7133`) and starts a turn.
  If the agent is busy, the message is queued exactly as any extension-sent user message is.

### 2.4 Listing

- Each command is registered with `ExtensionApi::register_command`
  (`crates/maho-ext-api/src/types.rs:6623`) so it appears in the slash autocomplete, `/help`, and
  RPC `get_commands`.
- Description shown: the front matter `description`; when absent, the first non-empty body line
  (same rule and truncation the prompt-template loader applies). The description carries a short
  source label so users can tell where it came from; the label must name the source
  (`user`, `project`, or `plugin <name>`) and, for nested commands, nothing more is required.
  Exact wording is free.
- `argument-hint` is passed as the command's argument hint.

## 3. Front matter effects

| Key | Type | Effect |
| --- | --- | --- |
| `description` | string | Listing text (§2.4). |
| `argument-hint` | string | Autocomplete hint (§2.4). |
| `model` | string | Model for this command (§3.1). Non-string or blank → ignored. |
| `agent` | string | Non-empty → run through the `task` tool as that agent (§4). |
| `subtask` | boolean | `true` → run through the `task` tool (§4) even without `agent`. |

### 3.1 `model`

Values seen in Claude Code files are Claude aliases (`opus`, `sonnet`, `haiku`), `inherit`, or
full model ids; OpenCode-style files use `provider/model`.

- `inherit` (any case) → treated as absent.
- Otherwise resolve the value with the model reference resolver the MIT profile already uses for
  delegated tasks (`maho-model-select`, see [model-selection.md](model-selection.md): exact
  `provider/id`, catalog aliases, fuzzy matching over available models).
- Resolved, direct command (no §4): the session switches to the resolved model for the turn the
  command starts, and switches back to the model that was active before the command when that turn
  ends (agent settled / aborted / errored). If the user changes the model while that turn runs, do
  not switch back. Use `ExtensionApi::set_session_model` for both switches: it changes this
  session only, so neither switch rewrites the saved default model in `settings.json` (an earlier
  draft named the persisting `set_model`, which is wrong for a one-turn override).
- Resolved, task-routed command: pass the canonical `provider/id` as the task's `model` parameter
  instead; the session model does not change.
- Not resolvable: show one warning notification that names the command and the value, then run
  the command without a model override. Never fail the command for this reason.

Recommendation and reason: before the removal the per-command model path existed but the value
was always discarded for Claude-sourced files, so no Claude user ever saw a model switch; a
permanent switch (the code path's intent) would also surprise users because Claude Code applies
`model` to that command only. A one-turn override matches Claude Code and is safe.

## 4. Routing through the `task` tool

Applies when `agent` is a non-empty string, or `subtask` is `true`. (`subtask: false` with an
`agent` still routes; `agent` alone is enough.)

- After substitution (§2.3) the command calls the session's `task` tool through
  `ExtensionApi::execute_tool` (`crates/maho-ext-api/src/types.rs:7273`) with parameters that match
  the HEAD schema of `maho-task` (`crates/maho-task/src/extension.rs:608-618`, required `task`):
  - `task`: the substituted text;
  - `agent`: the `agent` value, only when set;
  - `model`: the resolved `provider/id`, only when §3.1 resolved one.
  Nothing else is set (no `background`, `isolated`, `category`).
- Cancellation: aborting while the command runs (Esc / Ctrl+C, i.e. the command context's abort
  signal) cancels the tool execution; the child task must stop, not keep running detached.
- Result: when the tool returns, its result text is added to the conversation as a custom message
  of type `claude_command_result`, displayed in the transcript, included in the model context for
  later turns, and **not** starting a new turn by itself. The message details carry at least the
  command name and whether the tool reported an error.
- Errors: if the `task` tool is not registered for this session (for example a session too deep to
  spawn children, `crates/maho-task/src/extension.rs:704-710`), or the tool returns an error (such
  as an unknown agent), show one error notification naming the command and the reason. No silent
  fallback to a direct user message.

## 5. Plugin commands

- For each discovered plugin with a `commands/` directory: every `.md` file directly in it
  (non-recursive) is a command.
- Name: `<plugin name>:<file stem>` (`demo` plugin, `run.md` → `/demo:run`). The plugin name is the
  `name` from `discover_plugins` (manifest name or key-derived name).
- Front matter, substitution, `model`, routing: same as §2-§4. In addition, every
  `${CLAUDE_PLUGIN_ROOT}` in the body is replaced by the plugin's install directory before
  argument substitution.
- Source label: `plugin <name>`.
- Plugin problems reported by `discover_plugins` (missing install directory) are written to the
  debug log once per discovery; they are already shown as hook diagnostics by `maho-ext-hooks`, so
  do not raise a second user-facing notification.

## 6. Plugin skills

For each discovered plugin with a `skills/` directory:

1. **Skill root.** The `skills/` directory is added as a skill root through `resources_discover`
   (§7), so its skills appear in the model's available-skills listing, the `skill` tool and
   `/skill:<name>`, with the normal `maho-core` validation and collision diagnostics.
2. **Namespaced command.** Each child directory (or symlink to one) of `skills/` that contains a
   `SKILL.md`, and whose name does not start with `.`, also registers a command
   `<plugin name>:<skill name>`, where the skill name is the `SKILL.md` front matter `name` when
   non-blank, else the directory name. Running it sends a user message that contains:
   - the absolute skill directory, stated as the base for the skill's relative paths;
   - the `SKILL.md` body without front matter, with `${CLAUDE_PLUGIN_ROOT}` replaced;
   - the argument string, when non-empty, marked as the user's request.
   The command works from the plugin's own file even if the skill root lost a name collision in
   step 1, so `/demo:check` always reaches the plugin's `check` skill.
   Listing description: the skill's `description` plus the `plugin <name>` source label.
   A `model` key in `SKILL.md` follows §3.1. `agent`/`subtask` are not read for skills.

## 7. Claude skill roots

The extension's `resources_discover` handler returns, in this order, each that exists as a
directory:

1. `<claude dir>/skills`;
2. `<cwd>/.claude/skills` — only when the project is trusted (§11);
3. each discovered plugin's `skills/` directory, in plugin discovery order.

Skills in these roots use the normal Agent Skills format the `maho-core` loader accepts; a skill
that fails its validation produces that loader's existing diagnostic and is skipped. This is the
same mechanism `maho-skills` uses for its bundled root (`extension.rs:104-118`); emitting both
results from one handler or from two is an implementation choice.

## 8. Plugin MCP servers

Implemented in `maho-ext-mcp` `load_mcp_config` (`crates/builtins/maho-ext-mcp/src/config.rs:635`),
not by registering extension servers, so the servers get the same validation, hashing, trust and
manager UI as other Claude-sourced servers.

- Inputs: each discovered plugin whose `.mcp.json` exists. The file has the Claude shape
  `{"mcpServers": {"<name>": {...}}}`; read it with the existing reader (`read_config`).
- Before validation, replace `${CLAUDE_PLUGIN_ROOT}` in every string value with the plugin's
  install directory (`substitute_plugin_root`), then run the result through the same trusted-config
  path used for `~/.claude.json` (`trusted_config`, `config.rs:619-634`), so `${VAR}` expansion and
  validation are identical to the user's own Claude config.
- Server name: `<plugin name>:<server name>`. Source: `McpServerSource::Claude`; source path: the
  plugin's `.mcp.json`. Plugin files live under the user's Claude directory and were installed by
  the user, so they are trusted regardless of project trust.
- A server with `"disabled": true` is skipped. A file that is unreadable or invalid produces one
  diagnostic naming the plugin and path and is skipped; other plugins still load.
- Order of insertion into the resolved server map: global `mcp.json` servers, then plugin servers
  (plugin discovery order), then the four Claude config files, then the project `.omo/mcp.json`.
  Later insertions win on equal names, as today.
- Gate: plugin servers load under the same condition as the other Claude configs (§9).
- The resulting server's tools must be callable. If a `:` in the server name is not accepted by
  the tool-name path (MCP tool names, direct-tool exposure, `/mcp` UI), the implementer keeps the
  display name `<plugin>:<server>` and maps it to a valid tool-name form in that path; the test in
  §14 (T14) must prove a plugin server's tool is listed and callable.

## 9. Claude MCP import default

Finding: the audits list Claude MCP configs as "already covered" by `maho-ext-mcp`, but in HEAD
they load only when the user has written `"settings": {"importConfigs": ["claude"]}` into
`<agent dir>/mcp.json` or `.omo/mcp.json` (`config.rs:665-689`). Before the removal mhc loaded
`~/.claude.json`, `<claude dir>/.mcp.json`, `<cwd>/.mcp.json` and `<cwd>/.claude/.mcp.json`
without any opt-in. Users with only Claude Code MCP configs therefore lost their servers.

Recommendation (restore): treat an **absent** `settings.importConfigs` as `["claude"]`. An explicit
array is honoured as written, so `"importConfigs": []` turns the import (and plugin servers, §8)
off. Project trust gating of `<cwd>/.mcp.json` and `<cwd>/.claude/.mcp.json` stays exactly as it
is (untrusted → placeholder entries, `config.rs:736-763`); since the 2026-12-11 review fix a
project holding either file also makes mhc ask for a trust decision (§11). This changes a
senpi-ported default, so
add a row to `docs/divergences.md` and update any `maho-ext-mcp` test that asserts the old
default-off behaviour (`crates/builtins/maho-ext-mcp/tests/config.rs`). See Open question 3.

## 10. Related: plugin hooks are compiled out of `mhc`

Source evidence only (not exercised): `crates/maho-cli/Cargo.toml:98` depends on
`maho-ext-hooks` with `default-features = false`, and no manifest in the workspace enables its
`claude-plugins` feature, so `append_plugin_hooks` (`claude_plugins.rs:526`, gated by
`cfg!(feature = "claude-plugins")` at line 521) never runs in the shipped binary. Settings-file hooks still
load. claude-plugin-hooks.md says the feature is on for the MIT profile.

Recommendation: enable the feature for `maho-cli` (add `features = ["claude-plugins"]` to that
dependency). Verify with T16.

## 11. Trust rules

- User-level sources (`<claude dir>/commands`, `<claude dir>/skills`, installed plugins of every
  scope, plugin `.mcp.json`) are trusted: the user put them there or installed them through Claude
  Code. Plugin `project`/`local` scope is already restricted to the matching cwd by
  `discover_plugins`.
- Project-local sources (`<cwd>/.claude/commands`, `<cwd>/.claude/skills`) load only when
  `ExtensionContext::is_project_trusted()` (`crates/maho-ext-api/src/types.rs:2869`) is true at
  discovery time. When the project is not trusted and at least one of those directories exists,
  show one info notification per session naming the skipped directories and how to trust the
  project; load nothing from them.
- `has_trust_requiring_project_resources` (`crates/maho-core/src/trust_manager.rs:305`) must also
  return true when `<cwd>/.claude/commands` or `<cwd>/.claude/skills` exists, so that a project
  containing only these gets the normal trust prompt instead of silently skipping them.
- It also returns true when `<cwd>/.mcp.json` or `<cwd>/.claude/.mcp.json` exists (not in the home
  directory, where they are the user's own Claude files), so a project holding only an MCP file
  is asked about instead of being trusted by default and starting its servers. `maho-ext-mcp`
  already keeps the servers of an untrusted project's files as name-only placeholders (§9).
- When trust is granted during a session, the next `resources_discover` (trust grant reload or
  `/reload`) loads the project sources.
- This is stricter than the pre-removal behaviour, which loaded project commands and skills
  without a trust check. Keep it: project files are untrusted input that becomes prompts, and the
  rest of mhc already gates project resources this way. Record it in `docs/divergences.md`.

## 12. Precedence and conflicts

Commands, highest first:

1. Built-in interactive commands (`crates/maho-core/src/slash_commands.rs:43`, e.g. `model`,
   `help`, `reload`): a Claude command with the same name is not registered; one debug-log line
   names the file.
2. Commands registered by other extensions and prompt templates: they keep the name; the Claude
   command with that name is not registered (debug-log line). Mount `<builtin:claude-compat>`
   after the other builtins (after `skills` at `crates/maho-cli/src/cli/default_extensions.rs:144`)
   and check the session command catalog (`session_actions().get_commands()`, as
   `maho-skills/src/extension.rs:180-190` does) before registering.
3. Among Claude sources: project command > user command > plugin command > plugin skill command,
   for equal names. (Plugin names carry a `:` prefix, so collisions with user/project commands
   happen only if a user file is literally named like `demo:run.md`.)
4. Skills: `skill:<name>` entries are a different namespace; a Claude command never shadows
   `/skill:<name>`. The bare `/name` alias of skills.md D5 already yields to any registered command,
   so a Claude command named like a skill takes the bare name.

Skills: roots from §7 are extension-discovered, so a skill already loaded from a native root
(agent dir, `.agents/skills`, `.omo/skills`, bundled) keeps its name and the Claude copy produces
the existing collision diagnostic (`crates/maho-core/src/agent_session.rs:19619-19630`). Between
Claude roots, the order of §7 decides (first wins).

MCP servers: §8 ordering; untrusted placeholders and extension-server rules in `maho-ext-mcp` are
unchanged.

## 13. Not restored as-is (with reasons)

| Item | Recommendation | Reason |
| --- | --- | --- |
| Session-wide model switch from a command's `model` | Replace with one-turn override (§3.1) | Matches Claude Code; old path was effectively inert. |
| Loading project `.claude/commands`/`.claude/skills` without trust | Gate on trust (§11) | Safety divergence, consistent with other project resources. |
| OpenCode command directories (`.opencode/command(s)`, OpenCode config dirs) | Do not restore | User decision: no OpenCode support in mhc; the pre-removal mhc loader also excluded them. |
| `handoffs` front matter key | Do not restore | Parsed but never acted on before the removal; no consumer exists. |
| Claude Code `agents/` (user, project, plugin) | Not here | Belongs to the persona/agent defect; out of D6. |
| Claude Code body features `` !`cmd` `` (shell output inlining), `@file` inlining, `allowed-tools`, `disable-model-invocation` for commands | Do not implement now | Never supported by mhc; adding shell execution from Markdown needs its own trust design. List as follow-up. |
| Plugin manifest path overrides (`commands`, `skills`, `mcpServers` fields in `plugin.json`) | Follow-up | Pre-removal mhc used only the default directories; see Open question 4. |
| Caching of loaded commands across sessions in one process | Do not restore | Discovery on `resources_discover` is cheap and a cache hid file edits. |

## 14. Tests (given/when/then) and real-surface checks

Unit/integration tests live next to the code they test (`maho-skills` tests with temp dirs and
the `maho-test-support` faux session already in its dev-dependencies; `maho-ext-mcp/tests/config.rs`
for §8/§9; `maho-core` trust tests for §11). Every test builds its own temp home/Claude dir/cwd and
sets locations explicitly (no reliance on the real `$HOME`).

T1. User command with argument substitution.
Given `<claude>/commands/greet.md` with body `Say hi to $ARGUMENTS.` and no front matter.
When the session runs `/greet Ada Lovelace`.
Then a user message whose text contains `Say hi to Ada Lovelace.` is sent and a turn starts;
`get_commands` lists `greet` with description `Say hi to $ARGUMENTS.` (first line) plus a `user`
source label.

T2. Positional and missing placeholder.
Given `cmp.md` body `Compare $1 with $2` and `plain.md` body `Explain this`.
When running `/cmp a.rs b.rs` and `/plain the parser`.
Then the first message contains `Compare a.rs with b.rs`; the second contains `Explain this`
followed by a blank line and a part containing `the parser`. `/plain` with no arguments sends
exactly the body.

T3. Nested names and skipped directories.
Given `commands/git/commit.md`, `commands/.drafts/x.md`, `commands/dist/y.md`, a
`commands/notes.txt`, and a symlink `commands/loop -> commands`.
When discovery runs.
Then exactly `git/commit` is registered (plus nothing from `.drafts`, `dist`, `.txt`), and
discovery terminates.

T4. Front matter listing fields.
Given `deploy.md` with `description: Ship it` and `argument-hint: <env>`.
Then `get_commands` lists `deploy` with a description containing `Ship it` and argument hint
`<env>`. The hint is checked on the session's command catalog (`AgentSession::get_commands`, which
autocomplete reads). The RPC `get_commands` reply has no argument-hint field (unchanged from
senpi), so the hint is not observable over RPC; that is a known gap, not part of this test.

T5. Project overrides user; trust gate.
Given `<claude>/commands/review.md` (body `USER`) and `<cwd>/.claude/commands/review.md` (body
`PROJECT`).
When the project is trusted, `/review` sends a message containing `PROJECT`.
When the project is not trusted, `/review` sends `USER`, and exactly one info notification names
`<cwd>/.claude/commands`.

T6. Built-in and extension names win.
Given `<claude>/commands/model.md` and `<claude>/commands/skill.md`.
Then `get_commands` does not list a Claude-sourced `model` or `skill`; `/model` still opens the
built-in model selector and `/skill` still runs the `maho-skills` command.

T7. Routing with `agent`.
Given `audit.md` with `agent: explore` and body `Audit $ARGUMENTS`, and a faux session with a
recording `task` tool.
When `/audit src/lib.rs` runs.
Then the `task` tool is invoked once with `{"task": "...Audit src/lib.rs...", "agent": "explore"}`
and no `model` key; no user message is sent; after the tool returns `done`, a
`claude_command_result` custom message containing `done` is in the session and no new turn
started.

T8. Routing with `subtask: true` and model.
Given `fast.md` with `subtask: true` and `model: <alias that resolves to provider/x>`.
Then the `task` call has no `agent` key and `model` equal to `provider/x`; the session model is
unchanged afterwards.

T9. Task tool missing or failing.
Given `audit.md` as in T7 in a session without a `task` tool (and separately a `task` tool that
returns an error).
Then one error notification names `audit` and the reason; no user message is sent.

T10. Cancellation.
Given T7 with a `task` tool that blocks until its signal is cancelled and records cancellation.
When the command's abort signal fires.
Then the tool observes cancellation (awaited on that event with a bounded timeout, no sleeps) and
the command finishes without a result message.

T11. One-turn model override.
Given `big.md` with `model: <resolvable reference>` and session model M0.
When `/big x` runs and its turn settles.
Then during the turn the session model is the resolved model; afterwards it is M0 again. With a
user model change to M2 during the turn, the model stays M2 afterwards. With `model: nonsense`,
one warning names `big` and `nonsense`, and the turn runs on M0.

T12. Plugin commands.
Given an installed, enabled user-scope plugin `demo` (via `installed_plugins.json`) whose install
dir has `commands/run.md` body `Use ${CLAUDE_PLUGIN_ROOT}/bin/tool $ARGUMENTS`, and
`commands/sub/inner.md`.
Then `demo:run` is registered (not `demo:sub/inner`); `/demo:run now` sends a message containing
`<install dir>/bin/tool now`. With `enabledPlugins: {"<key>": false}` in Claude settings, nothing
from `demo` is registered.

T13. Plugin skills.
Given plugin `demo` with `skills/check/SKILL.md` (`name: check`, `description: Check things`) and
a native skill `check` in `<agent dir>/skills`.
Then `/demo:check foo` sends a message containing the plugin skill's body, its absolute directory
and `foo`; `/skill:check` still loads the native skill; a collision diagnostic names the plugin's
`SKILL.md`. Without the native skill, `check` appears in the available-skills listing.

T14. Plugin MCP servers.
Given plugin `demo` with `.mcp.json` `{"mcpServers": {"srv": {"command": "${CLAUDE_PLUGIN_ROOT}/srv"}}}`
and no `importConfigs` setting.
When `load_mcp_config` runs.
Then the resolved config has server `demo:srv` with source `claude`, source path the plugin's
`.mcp.json` and command `<install dir>/srv`. With `"importConfigs": []` it is absent. With
`"disabled": true` it is absent. A faux stdio server under that name exposes a tool that the
session lists and can call (proves the name maps to a valid tool name).

T15. Claude skill roots and trust.
Given `<claude>/skills/a/SKILL.md` and `<cwd>/.claude/skills/b/SKILL.md`.
Then `resources_discover` returns `<claude>/skills` always and `<cwd>/.claude/skills` only when
trusted; `has_trust_requiring_project_resources(cwd)` is true when only `<cwd>/.claude/skills`
(or only `.claude/commands`) exists, and also when only `<cwd>/.mcp.json` or
`<cwd>/.claude/.mcp.json` exists, but not for the home directory's own.

T16. Plugin hooks in the binary (§10).
Given a built `mhc` and a temp Claude dir with one enabled plugin whose `hooks/hooks.json` has a
`SessionStart` command hook writing a marker file.
When `mhc -p "hi"` runs against a faux/offline provider (or `--print-prompt-sizes`, which starts a
session without a model call).
Then the marker file exists.

T17. Reload.
Given a running session with `greet.md` registered.
When `greet.md` is deleted, `hello.md` added, and `/reload` runs.
Then `get_commands` lists `hello` and not `greet` (subject to Open question 2).

Real-surface checks (run once on the final build, with `HOME` and `CLAUDE_CONFIG_DIR` pointing
at a prepared temp tree, project trusted):

- RPC: `printf '{"id":"1","type":"get_commands"}\n' | mhc --mode rpc` lists `greet`,
  `git/commit`, `demo:run`, `demo:check` with their source labels, and `/mcp` (or the MCP status
  in RPC/TUI) shows `demo:srv`.
- TUI: start `mhc` in the temp project, type `/gr` and see `greet` with its description in the
  autocomplete; run `/greet Ada` and see the user message `Say hi to Ada.` in the transcript; run a
  routed command and see the task progress followed by the result block.

## Follow-ups (owner decisions 2026-12-10)

- Plugin manifest path overrides (`commands`, `skills`, `mcpServers` fields in `plugin.json`)
  are not supported in this change; only the default `commands/`, `skills/` and `.mcp.json`
  locations are read (Open question 4).
- Claude Code body features (`!\`cmd\``, `@file`, `allowed-tools`, `disable-model-invocation`)
  stay unimplemented (§13).

## Leak self-check

- [x] No fenced code block from the SUL tree; the spec has no code blocks at all. JSON fragments in
  tests are user-written file contents (interface facts).
- [x] No sentence translates or paraphrases a SUL comment, doc comment or prompt. Message texts
  (description labels, the user-request label, notifications) are specified by required facts only;
  the old wrapper tags and description prefixes are deliberately not reproduced.
- [x] No SUL constant table mirrored. The excluded-directory list in §2.1 is the writer's choice
  of common build/vendor directories, not a copy; interface facts (paths, `${CLAUDE_PLUGIN_ROOT}`,
  front matter keys, `installed_plugins.json`, `enabledPlugins`, `mcpServers`, `importConfigs`,
  `disabled`) are Claude Code / OpenCode / mhc formats.
- [x] Proposed identifiers are neutral (`claude_commands`, `claude-compat`,
  `claude_command_result`); none is an OmO-original name.
- [x] OmO-original features absent; D6 is a general compatibility feature that the repository owner
  ordered restored.
- Note: §13 and §3.1 state facts about pre-removal behaviour (model discarded for Claude files,
  no trust check, `handoffs` unused) learned from reading the SUL code for understanding; they are
  behavioural observations, not expression.

## Open questions

1. Nested command naming: keep the pre-removal mhc form `git/commit`, or follow current Claude
   Code, where a subdirectory only changes the description and the name is the file stem
   (`/commit`)? This spec picks `git/commit` (no new collisions, matches what mhc users typed).
2. Unregistering on reload: if `ExtensionApi` has no way to remove a registered command, removed
   files would keep a stale command until restart. Acceptable for now, or add an unregister call to
   `maho-ext-api`?
3. §9 flips the `importConfigs` default to import Claude MCP configs. Confirm the owner wants the
   senpi divergence (recommended, it restores pre-removal behaviour).
4. Should plugin manifest overrides (`commands`, `skills`, `mcpServers` in `plugin.json`) be
   honoured now, or stay a follow-up?
5. Should a routed command (§4) run in the background (`background: true`) so the input stays
   usable, instead of in the foreground as specified?

## Leak review (2026-12-10)

Reviewer: clean-room spec reviewer (separate session from the writer). Compared against
`crates/omo/claude-code-compat-core/**` and `crates/omo/components/maho-omo-claude-code/**` in
the pre-removal tree. Owner exception applied: Claude Code / mhc file locations, front matter keys,
placeholders and config keys are interface facts.

| Checklist item | Result |
| --- | --- |
| No fenced code block from the SUL tree | pass (no fenced code; JSON in tests is user-written file content) |
| No translation/paraphrase of SUL comments, doc comments or prompts | pass (the old description prefixes and wrapper tags are not reproduced; messages are specified by facts) |
| No SUL constant table mirrored row-for-row unless marked | pass (the §2.1 skipped-directory rule — dot-directories, `node_modules`, `target`, `dist`, `build` — differs from the old 14-entry excluded-directory constant) |
| No SUL test vectors reused as test values | **fixed**: T3's skipped directories `.hidden` and `node_modules` were two of the four directory names in the old loader's skip test; replaced with `.drafts` and `dist`. Other test inputs (`greet`, `Ada Lovelace`, `demo:run`, `demo:srv`) do not occur in the old tests. |
| No proposed identifier is an OmO-internal name | pass (`claude_commands`, `<builtin:claude-compat>`, `claude_command_result` do not exist in the SUL tree) |
| OmO-original features | absent (general compatibility feature) |

Changes made: T3 directory names only.
