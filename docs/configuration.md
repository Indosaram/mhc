# Configuration

mhc shares OmO's on-disk configuration: by default it reads and writes the same files the
TypeScript OmO on senpi uses, so an existing OmO setup (providers, models, auth, agents) works
without copying anything. Only the environment-variable prefix stays mhc's own (`MAHO_`).

## Locations

| Path | Contents |
| --- | --- |
| `~/.omo/agent/` | The agent directory. Override with `MAHO_CODING_AGENT_DIR` (also accepted: `SENPI_CODING_AGENT_DIR`, `PI_CODING_AGENT_DIR`, `OMO_CODING_AGENT_DIR`). |
| `~/.omo/agent/settings.json` (or `settings.jsonc`) | Global settings: default provider/model/thinking level, theme, packages, retry, terminal, permissions, ... `/settings` edits it. |
| `~/.omo/agent/models.json` | Custom providers and models (`providers.<id>.baseUrl`, `api`, `apiKey`, `models[]`); providers listed in `disabledProviders` are hidden. `mhc --list-models` shows the merged catalog. |
| `~/.omo/agent/auth.json` | Stored API keys and OAuth credentials (`/login`, `/logout`). |
| `~/.omo/agent/keybindings.json` | Keybinding overrides (`/hotkeys` lists the current bindings). |
| `~/.omo/agent/trust.json` | Saved project-trust decisions (`/trust`). |
| `~/.omo/agent/mcp.json` | MCP servers; also read from `<project>/.omo/mcp.json`, `<project>/.mcp.json` and `<project>/.claude/.mcp.json` (the project files only when the project is trusted). |
| `~/.omo/agent/sessions/` | Session transcripts, one directory per project. Override with `--session-dir` or `MAHO_CODING_AGENT_SESSION_DIR`. |
| `~/.omo/agent/skills/`, `prompts/`, `themes/`, `extensions/` | User skills, prompt templates, themes and extension markers. |
| `~/.omo/omo.jsonc` (or `omo.json`) | OmO harness config: `agents`, `categories`, `task`, `memory`, `team_mode`, ... The JSON Schema ships as `omo.schema.json` beside the binary. |
| `<project>/.omo/settings.json` | Project settings overrides (used only when the project is trusted). |
| `<project>/.omo/` and the legacy `<project>/.pi/` | Project `skills/`, `prompts/`, `themes/`, `extensions/` and `hooks/` (loaded only when the project is trusted). |
| `<project>/.omo/omo.jsonc` | Project OmO config, merged over the user file; the nearest ancestor directories are searched. Keys that name a program, a network destination or a credential are ignored in it (see below). |
| `<project>/AGENTS.md`, `CLAUDE.md` | Project instructions (disable with `--no-context-files`). |

`mhc doctor` reports which omo config files were loaded, the active config profile, configuration
problems and the model the session-start model profile resolves to. In a session, `/doctor`
renders the same report without leaving the TUI.

If you keep a separate agent directory (for example `MAHO_CODING_AGENT_DIR=~/.maho/agent`),
`mhc import-omo` copies settings, models, keybindings, auth, sessions and linked user extension
ports over from `~/.omo/agent` (see [cli.md](cli.md)).

## Keys only the user config may set

A project `omo.jsonc` is written by whoever wrote the repository, so mhc never lets one choose a
program to run, a network destination that receives your data or a credential, and never lets one
switch off a safety control you rely on. These keys are read only from `~/.omo/omo.jsonc`. In a
project file (any `.omo/omo.jsonc` in the working directory or a parent, at its top level, in its
harness blocks such as `[native]` and in its `profiles`) they are dropped when the file loads,
whatever the project-trust decision. A startup notice and `mhc doctor` name each dropped key, and
the setting stays as the user config, or the default, has it.

| Key | What it chooses |
| --- | --- |
| `computer.engine_path` | The program mhc launches for computer use |
| `git_master.git_env_prefix` | Environment variables put in front of the git commands the git-master skill runs; `GIT_PAGER`, `GIT_EDITOR`, `GIT_SEQUENCE_EDITOR` or `GIT_SSH` name the program git runs |
| `memory.sync.remote` | The git remote the memory repository is pushed to |
| `memory.reflection.sandbox` | The OS sandbox around the memory reflection and facts children |
| `memory.reflection.merge` | Whether a reflection run's branch waits for a manual merge |
| `memory.write_notice.enabled`, `memory.soul.edit_notice` | The notices that memory was written and that the soul was edited |
| `task.isolation.enabled`, `task.isolation.apply`, `task.isolation.backend` | Whether delegated tasks run in an isolated copy, whether an isolated task's changes are applied to the workspace by themselves, and which backend makes the copy (the `btrfs`, `zfs` and `overlayfs` backends run the programs `btrfs`, `zfs` and `fuse-overlayfs`) |
| `computer.stop_hotkey`, `computer.allow_host_relay_only_stop`, `computer.audit_log.enabled` | The computer-use stop chord, whether a session may rely on the host relay alone to stop, and the audit trail |

Every `memory.*` key above is also user-only under `memory.agents.<name>`. `omo.jsonc` has no
credential key; credentials live in `~/.omo/agent/auth.json`. A project can still set everything
else, including the instruction text of `agents.<name>.prompt`, `agents.<name>.prompt_append` and
`categories.<name>.prompt_append`: that text steers the model the way `AGENTS.md` does and names no
program, destination, credential or safety control. Model references (`model`, `models`) only pick
among the providers you have already configured.

A project's `.omo/codemode.json` follows the same rule for `environments` (where the eval kernel's
managed packages live, which installer provisions them and whether it does so by itself) and
`isolation` (how the kernel is isolated). Those come only from `~/.omo/agent/codemode.json`, also in
a project whose own `codemode.json` replaces the rest of your settings, and a notice at session
start names what was dropped.

## Lists that add up across layers

A value a project `omo.jsonc` sets replaces the same value from your user file, except for a few
lists that add up: `disabled_skills`, `mcp.disabled_builtins` and `exclude_models` (the
`provider/model` patterns delegated tasks never pick) hold the entries of every layer. A project
can add to them and can never remove what your `~/.omo/omo.jsonc` lists.

## MCP servers declared by a skill

In a skill's `mcp.json` sidecar or `SKILL.md` frontmatter, `timeout` sets the deadline
for each MCP request, in milliseconds. Use a positive number no greater than
`2147483647`; an invalid value leaves the default in effect. If the declaration also
sets the native `requestTimeoutMs`, that setting takes precedence in the built-in MCP service.
The request deadline does not extend the connection deadline.

Use `type: "sse"` for a legacy server that advertises a message endpoint on a GET
event stream. The client posts messages to that same-origin endpoint and reads replies
from the stream. For Streamable HTTP servers, use `type: "http"` or just `url`.
These skill settings do not grant access to environment variables or credentials.

## Ultrawork keyword activation

In either native build profile, add this to your user or project `omo.jsonc` to stop `ulw`,
`ultrawork`, and their mass aliases from activating ultrawork automatically:

```jsonc
{
  "keyword_detector": {
    "disabled_keywords": ["ultrawork"]
  }
}
```

- `disabled_keywords` is a denylist. It wins even if the same mode is in `enabled_expansions`.
- `enabled_expansions` is an optional allowlist. Omit it to keep the default, or use `[]` to allow
  no expansions. If set, it must include `ultrawork` for the keyword to activate the mode.
- The shared lists also accept `team`, `hyperplan`, and `hyperplan-ultrawork`; those entries do
  not activate separate modes in mhc.

The settings may also appear under `"[native]"` and in a named profile. Later config layers
replace each list they specify, not the entire `keyword_detector` object. The launch flag
`--ultrawork-disabled` can still disable activation regardless of the lists;
`--omo-senpi-ultrawork-disabled` is accepted as an alias of it. These settings do not block
ordinary prompt delivery or explicit skill invocation.

### Legacy OmO switches

mhc accepts the OmO build's kill switches so existing scripts keep working. They are hidden from
`mhc --help`. `--maho-omo-disabled`, or `OMO_SENPI_DISABLED=1` (exactly `1`), turns off the
OmO-derived workflow layer: the ultrawork engine, ulw-loop and ulw-execute continuation, claim
receipts and skill pointers. Core tools (task, memory, LSP, skills, MCP) stay on.

| Legacy flag | Turns off | Current flag |
| --- | --- | --- |
| `--omo-senpi-ultrawork-disabled` | the ultrawork keyword engine | `--ultrawork-disabled` |
| `--omo-senpi-ulw-loop-disabled` | automatic continuation of an open `mhc ulw-loop` run, its steer reminder and footer label | `--ulw-loop-disabled` |
| `--omo-senpi-ulw-execute-continuation-disabled`, `--omo-senpi-start-work-continuation-disabled` | automatic continuation of an open ulw-execute plan (`.omo/boulder.json`) | `--ulw-execute-continuation-disabled` |
| `--omo-senpi-claim-receipt-disabled` | the claim-receipt check | `--claim-receipt-disabled` |
| `--omo-senpi-skill-pointers-disabled` | the `ulw plan` / `ulw loop` / `ulw research` skill hints | `--skill-pointers-disabled` |
| `--omo-senpi-init-deep-advisor-disabled` | the session-start offer to run `/init-deep` | - |
| `--omo-senpi-onboarding-disabled` | the onboarding tour | - |
| `--omo-senpi-fallback-architect-disabled` | the hint that points at the `architect` category after a refusal fallback | - |
| any other `--omo-senpi-<name>-disabled` | nothing; a notice says the flag has no effect | - |

`--omo-senpi-claim-receipt-nudge` (alias of `--claim-receipt-nudge`) shows a notice when an answer
claims results that no check in the session backs; without it, the verdicts are only recorded.

## Side panel

`{"side_panel": {"enabled": true}}` in `omo.jsonc`, or `--side-panel` for one session, shows a panel
with the state of the session, its tasks and the changed files. In fullscreen mode it is a column on
the right, hidden while the terminal is too narrow (`side_panel.min_columns`). In regular mode it is
a block above the editor. `/side-panel-diff` opens the diff viewer.

## Session retention

Sessions are kept forever by default. Set `sessionRetentionDays` in `settings.json` to a whole number
from 1 to 36500 to delete idle `*.jsonl` sessions older than that many days from the default
sessions directory at startup (a custom `--session-dir` is never pruned). Other values (0, negative,
fractional) are rejected with a warning and nothing is pruned. Running sessions are protected by a
`<session>.jsonl.lock` sidecar file and are skipped. Note: OmO does not acquire mhc's `.jsonl.lock`
sidecar lock, so an idle session open only in OmO older than `sessionRetentionDays` could be pruned if
retention is enabled.

## Evidence retention

QA artifacts (screenshots, logs, transcripts) go under the project's `.omo/evidence/`. At session
start, every folder there whose newest file is older than `evidence.retention_days` (default 30) is
deleted; each `ulw/<session>` folder ages on its own. Set it to `0` to keep everything:

```jsonc
{
  "evidence": {
    "retention_days": 14
  }
}
```

The sweep never follows symlinks (a linked `.omo` or `.omo/evidence` stops it) and never runs in the
home directory or a directory that contains it. When a config file or value fails to load, the sweep
is skipped rather than falling back to the default. Disabling the `ulw-loop` extension disables the
sweep too. The first ulw-loop state write also creates `.omo/evidence/.gitignore` (`*`) when none
exists, so untracked evidence stays out of `git status`.

## Settings reference

The following settings can be configured in `~/.omo/agent/settings.json` (or `.omo/settings.json` in trusted project roots):

| Setting | Type | Default | Description |
| --- | --- | --- | --- |
| `permissionPreset` | string | `"full-access"` | Permission preset for tool execution. Available presets: `full-access` (default, as upstream; unrestricted tool execution without confirmation), `guarded` (allows actions within project and mhc-owned directories, asks before accessing external paths or credential files in interactive mode, refused in headless mode), `workspace`, `accept-edits`, `auto`, `read-only`, `ask`. |
| `bashEnvScrub` | boolean | `true` | Withholds secret-looking environment variables from model-run commands (bash, background sessions, monitors and the eval kernel): names ending in `_TOKEN`, `_SECRET`, `_API_KEY`, `_ACCESS_KEY`, `_PRIVATE_KEY`, `_PASSWORD`, `_CREDENTIALS` or `_AUTH`, plus `GH_TOKEN`, `GITHUB_TOKEN`, `NPM_TOKEN`, `DATABASE_URL` and others. A `gh` or `npm publish` that relies on such a variable therefore does not see it. `false` passes everything through, as upstream does. |
| `bashEnvPassthrough` | string[] | `[]` | Variables to pass through even though they look secret, e.g. `["GH_TOKEN"]`. Names are exact and case-sensitive. |
| `bashSandbox` | string | `"off"` | OS-level write confinement for bash, background sessions and monitors (not the eval kernel or `!` commands). `"off"`: unconfined. `"auto"`: confined when a runner is available. `"required"`: commands are refused when it is not. Uses `bwrap` on Linux and `sandbox-exec` on macOS; Windows has no runner, so `"required"` always refuses and `"auto"` runs unconfined with a notice. On Linux background processes end with the command, and `kill_bash`, not Ctrl+C, stops one. |
| `providerRiskConsent` | object | `{}` | Map of provider IDs (or `<provider>:rotation`) to ISO timestamp strings recording user risk consent for first-party-impersonating providers or multi-account rotation. Recorded via `/login <provider>` interactively or `mhc auth consent <provider>`. |
| `sessionRetentionDays` | integer | unset | Days to retain idle session transcripts before automatic pruning at startup (1 to 36500). Unset means keep forever. |
| `enableInstallTelemetry` | boolean | `false` | Opt-in flag to enable install telemetry. When false (default), no install telemetry is sent. |
| `autoUpdate` | boolean | `true` | An interactive session looks for a newer release at every startup and every few minutes while it runs, and installs it in the background. Only signed releases are installed, and only into an install made by the release installer; new sessions use the new version and running sessions keep theirs. Set to `false` to only show the "Update Available" notice and update with `mhc update`. `--offline`, `PI_OFFLINE` and `PI_SKIP_VERSION_CHECK` skip the check entirely. |

### When settings cannot be loaded

If `settings.json` cannot be loaded, or no home directory is found, mhc refuses every bash,
background and monitor command, because it cannot tell which variables to withhold or how to confine
the command. The error names the cause; fix it and start a new session.

`settings.json` and `auth.json` may be UTF-8, or UTF-16 with a byte order mark; they are saved as
UTF-8. A file that cannot be read is reported and never replaced. A symlinked file stays a link, and
a mount that refuses permission changes still saves.

mhc uses `HOME` when it is set and not empty, then `USERPROFILE`, then the account's home directory.
When none exists it stops; set one of them, or `MAHO_CODING_AGENT_DIR`.

### Commands and paths on Windows

- bash is Git Bash: the Program Files folders, a per-user install, Git on `PATH`, scoop, then another
  bash on `PATH`. WSL bash is used only when `shellPath` or `SENPI_GIT_BASH_PATH` names it.
- A change to the system or user environment reaches commands after mhc is restarted.
- Tool paths and permission patterns accept `/c/x` and `/tmp` (`%TEMP%`), and `~\` as well as `~/`.
- `cmd.exe` and PowerShell command lines are not parsed, so an allow rule for a specific command does
  not apply to them and mhc asks. Deny rules still apply.
- A hook's `command` runs in Git Bash, or in `cmd.exe` with a warning when there is none. `commandWindows`
  always runs in `cmd.exe`.
- An MCP server can use `"command": "npx"` directly, without `cmd /c`. Arguments of a `.cmd` program
  cannot contain line breaks.

A monitor `path` accepts `~`, `@`, `file://` and Git Bash drive spellings; `$HOME` is not expanded.

### File encodings

`read`, `edit` and `apply_patch` handle UTF-8, UTF-16 with a byte order mark, and CP949 (Korean
Windows). Edits keep the file's encoding and leave the untouched bytes as they were.

- CP949 is a guess from the bytes, and `read` says so. A file in another two-byte encoding can be
  mistaken for it.
- An edit is refused when the encoding is not recognized or cannot store a new character.
- `write` always stores UTF-8, and says so when it replaces a file in another encoding.
- `grep` does not find Korean text inside CP949 files.

### Computer use

Acting on this machine's desktop, with the `native` or the `desktop` backend, needs `/computer on` in
the session. Cua sandboxes do not. The `computer` permission rules for reading and for acting cover
both. The daemon script and oversized screenshots are stored in `<agent dir>/computer-use`.

`/computer stop` interrupts the running action at once. The stop chord (`computer.stop_hotkey`) works
in every window, but some Linux desktops give mhc no global key: GNOME before 48 has no portal for it.
Input then stays blocked, and `/computer on` says so. To accept stopping only with `/computer stop`,
set `computer.allow_host_relay_only_stop` to `true` and start a new session.

### Network certificates

Provider requests trust the bundled root certificates and the operating system's store, which is read
once, at the first HTTPS connection.
`SSL_CERT_FILE` (PEM) or `SSL_CERT_DIR` replaces the system store; `NODE_EXTRA_CA_CERTS` is not read.

### Network proxy

mhc uses the proxy from the environment (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`), then
the `httpProxy` setting of the user's settings.json, then the manual system proxy on Windows and
macOS. With the system proxy, localhost goes direct; `NO_PROXY=*` turns it off. `NO_PROXY` accepts host
names and networks such as `10.0.0.0/8`. `socks5://` resolves names on this machine, `socks5h://` at the
proxy. A change needs a restart.

Not supported: automatic configuration (PAC), NTLM and Kerberos login, and the system's exception for
names without a dot; add those hosts to `NO_PROXY`.

## Memory engine

Memory commits ignore inherited `GIT_*` repository and author variables.

To run without the engine, set `memory.enabled` to `false`, list `"memory"` in
`disabledBuiltinExtensions` in `settings.json`, or pass `--no-memory` for one run. A `--no-session`
run keeps the memory tools but starts none of the lanes below (facts, reflection, dreams).

With `memory.enabled` on (the default) and `git` on `PATH`, `<builtin:memory>` runs a git-backed
memory engine next to the `retain`/`recall` tools:

- **Store.** Each project gets an identity: `memory.agent` when it is set to something other than
  `auto`, else `<repository name>-<8 hex of SHA-256 of the canonical origin URL>`
  (`memory.auto_identity: "remote"`, the default), so every checkout path, linked worktree and
  machine of one repository share a store; a directory without a git `origin` keeps
  `<directory name>-<8 hex of SHA-256 of the absolute path>`. An explicit `"path"` keys by the
  working directory itself and `"git"` by the main checkout path. A new remote-keyed store adopts
  this checkout's earlier path-keyed stores (merging their content, ledger in
  `runtime/adoptions.json`; the old stores are kept). The store is `$MAHO_MEMORY_HOME/agents/<identity>/repo` (default
  `~/.omo/memory`), a git repository seeded with a persona, a human card, boundaries, a
  self-aware summary, a self-observations log and a `memory-discipline` skill. A session keeps the
  identity it started with (a `memory-binding` session entry). `memory.agents.<identity>.*`
  overrides the other `memory.*` keys for one identity.
- **Prompt.** Every turn, the committed `system/*.md` files are placed in the system prompt and
  every other memory file is listed by path (`memory.projection.max_bytes`,
  `memory.projection.max_entries_per_directory`, `memory.compile_warn_tokens`).
- **Tools.** `memory_apply_patch` edits the store with an apply_patch envelope and commits the
  change; `memory_search` (`memory.search.enabled`) searches it.
- **Recall.** On each prompt, up to `memory.recall.max_items` (default 1) matching notes join the hidden
  recall message, each shown once per session until it changes (`memory.recall.enabled`). While the
  agent works, a helper model (the model of `categories.<memory.recall.category>`, else the session
  model) may point it at a stored note that would change its next step with an `Aha moment!` hint, at
  most twice in 10 minutes and never by starting a turn; `memory.recall.tool_budget`,
  `.max_concurrent_wakes`, `.sidecar_max_tokens`, `.event_caps.*` and `.query_expansion` bound it,
  and `memory.project_scope.nudge`/`.recall` add the notes of another project's store the agent
  touches. `memory.nudge.every_user_turns` turns without a save add a reminder to use
  `memory_apply_patch` (`memory.nudge.enabled`).
- **Facts.** Every `memory.facts.debounce_settles` settled turns, and at shutdown, a model
  (`memory.facts.model`, else the session model) extracts durable facts into
  `notes/facts/<YYYY-MM>.md` (`memory.facts.enabled`; person facts only with
  `memory.people.enabled`). At exit the remaining conversation is handed to a detached
  `mhc memory run-lane --facts-session`, so quitting never waits on a model.
- **Agreements.** The same extraction records standing agreements in `system/agreements.md`
  (`memory.agreements.enabled`): a rule the agent keeps breaking is flagged `needs-human` at
  `memory.agreements.needs_human_threshold` breaks and announced with a card; `/agreements` lists
  them and adds, acknowledges (`ack <id>`) or drops them (`memory.agreements.max_items`).
- **Reflection.** After `memory.reflection.trigger.step_count` steps, after a compaction, or on
  `/reflect [--recent N | --conversation <ids>] [focus]`, a child `mhc` (model of `categories.<memory.reflection.category>`, else the
  session model) revises memory in a git worktree from a detached `mhc memory run-lane`, so the run outlives the
  session; a valid result is merged, and a run whose launcher died is cleaned up and re-run. `/dream
  [--auto | --recent N | --conversation <ids> | --from transcript:<path>] [--to <doc>] [focus]`
  does the same across recent conversations; idle and shutdown dreams follow `memory.dream.*`.
  `mhc memory run-lane --identity <id>` runs a reserved run in the foreground.
  `memory.reflection.merge: "integration"` keeps each run on a `memory-run/<id>` branch for a manual
  `git merge`, `memory.reflection.max_concurrent_runs` caps the runs of all identities at once, and
  `memory.reflection.sandbox` (`auto`, `required`, `off`) runs the child under `bwrap` or
  `sandbox-exec` where one exists. On Linux `required` refuses to run the child, and names the link,
  when a symbolic link in a directory the child may write (such as `~/.omo`) leads to something it
  must not change: `extensions`, `skills` or `bin` in the agent directory, `~/.omo/omo.jsonc`,
  `~/.omo/omo.json` or the memory root. `bwrap` cannot protect the link itself. Relative links used
  to start in earlier versions. `auto` runs the child and protects only what the link leads to.
- **Sync.** After an engine commit the branch is pushed to `memory.sync.remote` (else `origin`)
  when one exists and `memory.sync.enabled` is on.
- **Recall-only sessions.** A session opened with `context.memory_write = "deny"` keeps
  `recall`, `memory_get` and `memory_search` but not `retain`, `memory_forget` or
  `memory_apply_patch`; `write`/`edit` are refused under the memory root and the mnemopi data
  directory, `/memory` keeps only `view`, `status`, `stats`, `engine`, `search` and `doctor` (its
  `--fix` is skipped), `/reflect`, `/dream`, `/remember`, `/init`, `/agreements` changes and the writing
  forms of `/memfs`, `/memory-repository` and `/facts` are refused, and no facts or reflection run
  reads the session.
- **Owner requests.** A supervisor teaches, forgets and corrects memory with the
  `memory_receipts`, `memory_forget` and `memory_correct` extension requests. Taught items are
  committed under `system/owner/`; receipts and suppressed lines are kept in
  `runtime/owner-receipts.jsonl` and `runtime/suppressions.jsonl`, and the facts and reflection
  runs never write a suppressed line back. A forget is not erasure: git history, those runtime
  files and existing session transcripts still contain the text.

`/memory` shows what the store has committed (system blocks, other memory paths, skills) and what is
still uncommitted; `/memory engine` and `mhc memory status` show the identity, store and state;
`/memory doctor [--json] [--fix [--dry-run]]` checks the store (the built-in `/doctor` adds a one-line
summary) and `/memory unlock <path>` removes a stale git lock file after a confirmation. The other
memory commands are `/remember <text>`, `/init`, `/recompile`,
`/memfs <status|init|sync|repair|reset|backup|restore|diff|tokens>` (`repair` rewrites the store's git
hooks and names unnamed skills), `/memory-repository <set|unset|status|push> [url]` (a push-only
mirror), `/sleeptime`, `/search <query>`, `/people`, `/facts [retry]`, `/palace` and `/agreements`. The footer's `mem:<identity> <age>` segment follows
the store and is refreshed by every command that commits: `*` marks uncommitted changes, `(+N)`
unreflected steps, `!N` consecutive failed reflection runs and ` sync blocked` a failed push. Skills in
`<repo>/skills` join the session's skills. `mhc --omo-memory-mcp` serves the git store over MCP
(`mhc --memory-mcp` still serves the mnemopi banks), and `mhc --memory-hook <stage>` is what the git
hooks of a store call.

## Environment variables

Prefixed variables are looked up as `MAHO_<NAME>`, then `SENPI_<NAME>`, then `PI_<NAME>`, then `OMO_<NAME>`; the first
one that is set wins. The table uses the canonical spelling shown by `mhc --help`.

| Variable | Effect |
| --- | --- |
| `MAHO_CODING_AGENT_DIR` | Agent directory (default `~/.omo/agent`). Also recognized as `OMO_CODING_AGENT_DIR`, `SENPI_CODING_AGENT_DIR`, `PI_CODING_AGENT_DIR`. |
| `MAHO_CODING_AGENT_SESSION_DIR` | Session storage directory (overridden by `--session-dir`). |
| `MAHO_MEMORY_HOME` | Root of the persistent memory store (default `~/.omo/memory`). |
| `MHC_MEMORY_LANE` | Set (to `reflection` or `facts`) by the memory engine for the children it starts; a process with it set runs no memory engine of its own. Not meant to be set by hand. |
| `PI_OFFLINE` | `1`/`true`/`yes` disables startup network operations (same as `--offline`). |
| `PI_PACKAGE_DIR` | Override the package directory (resources beside the executable). |
| `MAHO_SKILLS_ROOT` | Override the builtin skills root (default `<executable dir>/skills`). Must be an absolute path to a readable directory; an invalid value is reported once and the default is used. `OMO_BUNDLED_SKILLS_DIR` and then `OMO_SENPI_SKILLS_ROOT` are accepted as older aliases when `MAHO_SKILLS_ROOT` is unset or empty. |
| `OMO_SENPI_DISABLED` | `1` (exactly) turns off the OmO-derived workflow layer: the ultrawork engine, ulw-loop and ulw-execute continuation, claim receipts and skill pointers. Core tools stay on. |
| `PI_RULES_DISABLED`, `PI_RULES_MAX_RULE_CHARS`, `PI_RULES_MAX_RESULT_CHARS` | Builtin rules switch and size caps. |
| `PI_TELEMETRY` | Override install telemetry when set to `1`/`true`/`yes` (force enable) or `0`/`false`/`no` (force disable), taking precedence over the `enableInstallTelemetry` setting. |
| `DO_NOT_TRACK` | Standard privacy variable: `1`/`true`/`yes` disables all telemetry and usage event dispatch across all subsystems. |
| `OMO_DISABLE_POSTHOG` | `1`/`true`/`yes` explicitly disables OmO PostHog telemetry event dispatch. |
| `OMO_SEND_ANONYMOUS_TELEMETRY` | `0`/`false`/`no` opts out of anonymous telemetry collection. |
| `OMO_CODING_AGENT_DIR` | Legacy / compatibility alias for `MAHO_CODING_AGENT_DIR` to override the agent directory. |
| `MAHO_MACOS_INHERIT_TCC` | macOS, installed `mhc` only. `1` (exactly) makes mhc use the privacy permissions of the terminal app that started it instead of its own. Only this spelling is read. |
| `PI_SHARE_VIEWER_URL` | Base URL for `/share`. |
| `<PROVIDER>_API_KEY` | Provider credentials: `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `DEEPSEEK_API_KEY`, `OPENROUTER_API_KEY`, `AWS_*` for Bedrock, `AZURE_OPENAI_*`, ... `mhc --help` lists all of them. |

Credentials for a built-in provider resolve in this order: `--api-key` (runtime override), the
stored credential in `auth.json` (a value may be a `!command` that prints the key), then the
provider's environment variable. Custom providers in `models.json` carry their own `apiKey`.

A `!command` may ask for a password on the terminal. It has 30 seconds; one that takes longer is ended
and not started again until mhc is restarted, and the error names it.

### macOS privacy permissions

mhc asks macOS for permissions under its own name, so a permission given to Terminal or iTerm does not
apply to it. If a command run by mhc cannot read a protected folder such as `~/Library/Mail`, open
System Settings > Privacy & Security > Full Disk Access and add `~/.local/share/mhc/mhc` (the `mhc` in
your install folder). Its path stays the same across updates.

To use the terminal's permissions instead, start mhc with `MAHO_MACOS_INHERIT_TCC=1`; computer use then
needs its permissions on the terminal app as well.
