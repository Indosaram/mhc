# CLI reference

`mhc --help` is the authoritative list; this page groups it and adds the subcommands that the
top-level help does not print. Source: `crates/maho-cli/src/cli/help.txt` and the dispatch in
`crates/maho-cli/src/main.rs`.

```text
mhc [options] [--] [@files...] [messages...]
```

With no prompt `mhc` opens the interactive TUI. `@path` attaches a file or image to the first
message; every other positional argument is a message. Text files and piped stdin may be UTF-8, UTF-16
with a BOM or CP949; other text is read with replaced characters and a warning.

## Subcommands

| Command | Purpose |
| --- | --- |
| `mhc install <source> [-l]` | Install an extension package (`npm:`, `git:`, URL or local path) and add it to settings. `-l` writes project settings (`.omo/settings.json`). |
| `mhc remove <source> [-l]` / `mhc uninstall` | Remove a package and its source from settings. |
| `mhc update [source\|self\|mhc]` | Update mhc, extensions or model catalogs (`--self`, `--extensions`, `--models`, `--all`). `--force` verifies the latest release and repairs the installed copy; it never downgrades. |
| `mhc list` | List installed packages from settings. |
| `mhc config [-l]` | TUI to enable/disable package resources; Tab switches global/project scope. |
| `mhc auth check --provider <p>` | Check provider readiness (`--json`, `--credentials`, `--no-refresh`). |
| `mhc auth print-api-key --provider <p>` | Print the resolved API key for an external client. |
| `mhc auth print-bearer-token --provider <p>` | Print an OAuth bearer token, refreshing it when expired (`--min-expiry <duration>`). |
| `mhc auth consent <provider> [--rotation] [--revoke] [--yes]` | Record (or with `--revoke` remove) user risk acknowledgement for first-party-impersonating providers (`anthropic` with OAuth subscription tokens, `anthropic-subscription`, `chatgpt-subscription`, `github-copilot`, `kimi-coding`, `devin`, `cursor`) or for automatic multi-account rotation (`--rotation`). Stored as `providerRiskConsent.<provider>` in global settings. In non-interactive environments, `--yes` is required. |
| `mhc doctor` | Read-only diagnostics: which configuration files were found and loaded, configuration problems, the active config profile and the model the session-start model profile resolves to. |
| `mhc ulw-loop <command>` | The ulw-loop goal ledger (`create-goals`, `status`, `criteria`, `record-evidence`, `checkpoint`, ...). `mhc ulw-loop help` prints the full usage. |
| `mhc gateway list [--json]` / `mhc gateway send <session> <message…> [--steer] [--from <user>]` | List the live sessions that accept gateway messages, or deliver a message into one (session id, name or unique id prefix). |
| `mhc schedule <command>` | Schedule and manage background task executions. |
| `mhc models discover` | Discover and test available model provider endpoints. |
| `mhc senpi-install <install\|uninstall>` | Register (or unregister) the OmO JavaScript Senpi companion plugin in the `packages` list of the shared `settings.json`, backing it up first; prints one JSON line. The plugin is part of the OmO JavaScript distribution and is not shipped with mhc: point `OMO_SENPI_PLUGIN_PATH` at it (default `./packages/omo-senpi/plugin`). |
| `mhc import-omo [--from <dir>] [--force]` | Copy `settings.json`, `models.json`, `keybindings.json`, `auth.json`, `sessions/` and linked user extension ports from an OmO/senpi agent directory into mhc's agent directory (new files are `0600`). mhc already reads `~/.omo/agent`, so without `--from` this is a no-op unless `MAHO_CODING_AGENT_DIR` points elsewhere. Existing entries are refused unless `--force`. |
| `mhc memory <command>` | Long-term memory: `status`, `search`, `remember`, `forget`, `update`, `search-sessions`, `prune`, `import-legacy`, `run-lane`, `mcp`, and the local sync port `sync-identities`, `sync-export`, `sync-apply`. `mhc memory help` prints the full usage. |
| `mhc host <ensure\|status\|stop\|handoff\|shard-path\|gc>` | Get, inspect or end the shared RPC host daemon; `shard-path` derives a shard path without host contact, `gc` collects dead endpoint records. One JSON line per call. |
| `mhc host session <open\|close\|unload\|model\|prompt\|steer\|abort\|read\|state\|list\|wait>` | Drive a session on that host from a short-lived client: open (optionally named, modelled and prompted), unload, close, prompt/steer/abort, read transcripts, change model, list sessions, or wait for idle/done. References accept a host session id, durable session id, path or name. |

Every subcommand above accepts `--help` (or `-h`) and prints its own usage.

`app-server` has been removed. Use `mhc --mode rpc` for process integration over stdin/stdout.
This is not a drop-in replacement for the Codex app-server protocol; clients must use the mhc RPC protocol.

Project trust: `--approve` / `-a` trusts project-local files (`.omo/`, project extensions, hooks,
language servers and formatters in `node_modules/.bin`) for one run, `--no-approve` / `-na`
ignores them. `/trust` in the TUI saves the decision.

The TUI asks for a trust decision when the project holds settings, MCP or LSP config, a `loop.md`,
extensions, skills, prompts, themes, `SYSTEM.md` or `APPEND_SYSTEM.md` in `.omo/` (or the legacy
`.pi/`), an MCP file (`.mcp.json`, `.claude/.mcp.json`), Claude Code commands or skills
(`.claude/commands`, `.claude/skills`), `.agents/skills`, agent definitions (`.omo/agents`), or a
`node_modules/.bin` directory in the project folder or a parent. Other runs treat such a project as
untrusted until a decision is saved, `--approve` is passed or `defaultProjectTrust` allows it.

## Main options

| Area | Flags |
| --- | --- |
| Model | `--provider <name>`, `--model <pattern>` (`provider/id`, optional `:<thinking>` suffix), `--thinking off\|minimal\|low\|medium\|high\|xhigh\|max`, `--models <patterns>` (narrows the default model of a new session, Ctrl+P cycling and the model selector's first view to the matches, globs allowed; an explicit `--model` still applies), `--api-key <key>`, `--list-models [search]` |
| Mode | `--print` / `-p` (one shot), `--mode text\|json\|rpc`, `--tui-mode regular\|fullscreen`, `--offline` |
| Sessions | `--continue` / `-c`, `--resume` / `-r`, `--session <path\|id>`, `--session-id <id>`, `--fork <path\|id>`, `--session-dir <dir>`, `--no-session`, `--name` / `-n <name>`, `--export <file> [out.html]` |
| Tools | `--tools` / `-t <list>` (allowlist), `--exclude-tools` / `-xt <list>`, `--no-tools` / `-nt`, `--no-builtin-tools` / `-nbt` |
| Permissions | `--permission <rules>` (`tool=action` or `tool:pattern=action`, separated by commas; repeatable, see [Permission flags](#permission-flags)), `--permission-preset <name>` |
| MCP | `--mcp-config <file>` (MCP servers for this session only, from one JSON file; see [Session MCP servers](#session-mcp-servers)), `--no-mcp` (no MCP server at all for this run: configured, plugin, skill and built-in ones (`ast_grep`, `context7`, `grep_app`, `git_bash`) are neither started nor contacted; `--mcp-config` is unknown beside it) |
| Memory | `--no-memory` (run without the long-term memory engine: no tools, no recall in the prompt, no background lanes), `--no-memory-lanes` (keep the tools, start no background lanes) |
| Prompt | `--system-prompt <text>`, `--append-system-prompt <text\|file>` (repeatable), `--no-context-files` / `-nc` (skip `AGENTS.md` / `CLAUDE.md`) |
| Resources | `--extension` / `-e <path>`, `--no-extensions` / `-ne`, `--skill <path>`, `--no-skills` / `-ns`, `--prompt-template <path>`, `--no-prompt-templates` / `-np`, `--theme <path>`, `--use-theme <name>`, `--no-themes` |
| RPC host | `--headless` (serves `<agent dir>/rpc/headless.sock` until it is stopped, or the `--listen` address), `--multi-session`, `--listen <stdio://\|unix://path>`, `--session-runtime in-process\|worker` |
| Misc | `--verbose`, `--list-tips`, `--version` / `-v`, `--help` / `-h` |
| Delegation | `--no-omo-task` (no `task`, `workflow`, `workpool` or `team_*` tools for the session), `--no-omo-task-usage-hint` (skip the hidden once-per-session guidance for those tools) |

Extensions can register more flags; they are listed at the end of `mhc --help`. The delegation
tools can also be removed in settings with `"disabledBuiltinExtensions": ["task"]` (and
`"workpool"` for the worker side), and the memory engine with `"disabledBuiltinExtensions": ["memory"]`.
An `enabledBuiltinExtensions` list that does not name `memory` keeps it on.

`--no-extensions` only turns off extension discovery, so memory and MCP servers stay; use
`--no-memory` and `--no-mcp` for those. Delegated tasks, threads, memory lanes and scheduled jobs a
session starts inherit both flags. A `--no-session` run never starts facts extraction, reflection or
dreaming, `/reflect` and `/dream` included, and what it starts runs with `--no-memory-lanes`.

### Permission flags

Every `--permission` on the command line counts, in order, as if the rules stood in one value; the
last matching rule wins. A later flag can add rules, also an exception to an earlier one
(`--permission bash=deny --permission "bash:git status=allow"`), but it never lifts an earlier deny:

- When it contradicts the deny (`--permission bash=deny --permission bash=allow`), or when
  `--permission-preset` names two different modes, mhc says so and stops with exit code 2.
- When it is not certain to be an exception, the deny stays. That is so for every deny of a path, as one
  file has many spellings: after `--permission read:secret=deny`, `--permission read:./secret=allow` does
  not open the file.

A preset does not lift a `--permission` rule, wherever it stands. To make an exception to the deny of a
path, write both rules in one value, separated by a comma.

### Git Bash on Windows

The Git Bash window (mintty) is not a Windows console, so the terminal UI, `mhc config`, `mhc setup`
without `--provider` and the `--resume` picker stop there with advice. Use Windows Terminal, run
`winpty mhc`, or set `MSYS=enable_pcon` before the window starts. `-p` and the JSON and RPC modes work
as they are.

## Session MCP servers

`--mcp-config <file>` attaches MCP servers to one run without touching any settings file. The file
is JSON of the form `{"mcpServers": {"<name>": {...}}}`, and each entry uses the same schema as an
entry in `~/.omo/agent/mcp.json` (see [configuration.md](configuration.md#locations)): `command`,
`args` and `env` for a stdio server, or `url`, `headers`, `bearerTokenEnv` and `auth` for a remote
one.

```json
{
  "mcpServers": {
    "docs": { "url": "https://mcp.example.com/mcp", "bearerTokenEnv": "DOCS_MCP_TOKEN" },
    "local": { "command": "my-mcp-server", "args": ["--stdio"] }
  }
}
```

The flag takes a single file path: inline JSON is not accepted, so a token kept in the file never
shows up in the process list, and if the flag is repeated only the last value is used. A relative
path is resolved from the directory mhc was started in. The servers are held in memory for that
process only: mhc never writes them to `mcp.json` or any other file, and it re-attaches them
whenever the session restarts in the same process (`/new`, resume, fork, session switch). `${VAR}`,
`${VAR:-default}` and `bearerTokenEnv` are read from the environment of the mhc process; command
substitution (`$(...)` or a leading `!`) is rejected. For that session a server from the flag
replaces a same-named server from any other source (global, project, Claude Code or extension
config), and a diagnostic names the source it replaced.

A file that is missing, unreadable, not valid JSON or without an `mcpServers` object is reported
as an error (on stderr and, with `--mode rpc`, on the RPC stream) in a message that starts with
`--mcp-config <path>:`. The session still starts and every other MCP server still loads; only the
servers from the flag are absent. A single invalid server entry (a schema error, or a value using
command substitution) costs only that server: it is reported on the same channels as
`--mcp-config <path>: skipped MCP server '<name>': <reason>`, the reason never quotes the rejected
value, and the file's other servers still attach.
Servers from the flag are trusted like the global `mcp.json`, not gated by project trust, and a
stdio entry runs its command with the caller's trust, so only pass files you control.

## Interactive slash commands

Built in (`crates/maho-core/src/slash_commands.rs`): `/settings`, `/model`, `/thinking`,
`/scoped-models`, `/favorite-models`, `/tree`, `/fork`, `/clone`, `/new`, `/resume`, `/session`,
`/rename` (`/name`), `/export`, `/import`, `/share`, `/copy`, `/compact`, `/login`, `/logout`,
`/trust`, `/reload`, `/hotkeys`, `/changelog`, `/doctor`, `/quit` (`/exit`). Extensions, skills
(`/skill:<name>` or `/<name>`) and prompt templates add more; type `/` in the editor to list them.
`/hotkeys` shows the keybindings, which can be overridden in `keybindings.json` in the agent
directory. `/doctor` renders the same read-only configuration and model-profile report as
`mhc doctor` in the transcript, without leaving the session.

The delegation extension adds `/tasks [--all]`: without an argument it lists the delegated tasks
of this session, one detailed row each (status, marked `held` while the session is stopped,
agent, model or category, spend, turns, tool calls and elapsed time); `--all` lists the tasks of
every session under this agent directory, grouped by session, without changing any of them.
