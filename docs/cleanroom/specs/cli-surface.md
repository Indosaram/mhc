# CLI surface: every advertised command dispatches

Clean-room spec for the `maho-cli` command surface that the OmO removal (commit 973103fe7) left
broken. Owner crate: `crates/maho-cli` (`src/main.rs`, `src/cli/help.txt`, `docs/cli.md`,
`tests/help_fast_path.rs`). HEAD below means the MIT tree `/home/projects/mhc-wt/omo-regressions`.

| Defect | What is wrong at HEAD | Section | Recommendation |
| --- | --- | --- | --- |
| (rule) | A word in the help `Commands:` section can fall through to a chat prompt | 1 | New invariant + enumerating test |
| B10 | `mhc memory` dispatches but is not in `help.txt` / `docs/cli.md` | 2 | Restore listing |
| B7 | `mhc senpi-install` is listed in help but nothing dispatches it | 3 | Restore the settings-registration behaviour; do not restore the broken launcher (reason given) |
| B8 | `mhc import-omo` is gone and falls through to chat | 4 | Restore as before |
| B9 | `mhc mini` is gone; three internal process roles parse but always error | 5 | Restore `mhc mini` and its roles from MIT sources |

Inputs for the implementer: this file, HEAD, and the MIT senpi sources. Do **not** open
`crates/maho-cli/src/senpi_install.rs` or `crates/maho-cli/src/import_omo.rs` from the pre-removal
tree: the first is an OmO-derived module and the second was on the clean-room exclusion list of
earlier phases (`docs/cleanroom/provenance/phase1-env.txt`). Section 5 names the pre-removal files
that *are* MIT (senpi ports) and may be restored.

---

## 1. Rule: every `Commands:` word dispatches

### Behaviour

`crates/maho-cli/src/cli/help.txt` lines 6-26 (the block between `Commands:` and the blank line
before `Options:`) is the public command list. For every command phrase listed there:

1. `mhc <phrase> ...` is handled by that command's own handler. It never reaches
   `maho_cli::cli::args::parse_args` (HEAD `main.rs:531`) and so never becomes a chat prompt,
   an interactive session, or a print-mode model call.
2. `mhc <phrase> --help` and `mhc <phrase> -h` print that command's own usage on stdout, exit 0,
   make no network request, and create no session file. The usage text contains the literal
   string `mhc <phrase>` (for example `mhc senpi-install`). It is never the top-level help.

Today rule 2 is broken twice over:

- `root_metadata_output` (HEAD `main.rs:72-119`) answers *any* argv containing `--help`/`-h` with
  the top-level help (when the help-flag cache resolves, `main.rs:100-117`), except for the
  package commands and `models discover` (`main.rs:73-83`). It runs at `main.rs:197`, before
  `doctor`, `host`, `schedule`, `auth`, `config` are dispatched (`main.rs:252-529`). So
  `mhc doctor --help` can print the top-level help even though `doctor_mit.rs:14` implements
  its own.
- Several handlers have no `--help` at all. Checked at HEAD by grepping each file for a help
  branch: `cli/session_gateway.rs` (gateway), `cli/usage_stats.rs` (usage),
  `cli/user_home.rs` (home), `cli/project_context.rs` (init-deep), `cli/host_command.rs` (host;
  it prints its usage only on an unknown argument) have none; `doctor_mit.rs:14`,
  `schedule_command.rs:174`, `models_command.rs:78`, `first_run.rs:174` (setup),
  `long_term_memory.rs:158` (memory), the package commands and `auth` do.

### Where

- Put one table of public command words in `maho-cli` (suggested: `src/cli/command_words.rs`,
  exported from `lib.rs`). Each entry is a command phrase as printed in help (`models discover`
  is one two-word phrase). `main.rs` consults it in one place:
  - `root_metadata_output` returns `Ok(None)` for `--help`/`-h` when `argv` starts with a
    listed phrase, extending the existing exclusion at `main.rs:77-83`, so the command's own
    handler answers.
  - The existing dispatch blocks stay where they are; the new commands of sections 3-5 dispatch
    before `root_metadata_output` (next to `run_memory_entry` at `main.rs:177`).
- Add a `--help`/`-h` branch to every handler listed above that lacks one. The text is new;
  required facts: the line `Usage: mhc <phrase> ...` with the subcommands/flags it accepts.
- `help.txt` line 26 (`mhc <command> --help ...`) must say that every command above accepts
  `--help` instead of listing seven of them.

### Tests (`crates/maho-cli/tests/help_fast_path.rs`, plus one new subprocess test file)

Replace the hand-kept `ALL_SUBCOMMANDS` array (HEAD `help_fast_path.rs:41-55`, which still lists
`senpi-install`) and the `main.rs` string scanner (`help_fast_path.rs:57-77`) with a parser of
`help.txt` itself.

Parsing rule for a command phrase: in the `Commands:` block, take each line that starts with two
spaces and `mhc `; skip the `mhc <command> --help` line; the phrase is the run of bare words
(lowercase letters, digits, `-`) after `mhc ` up to the first token starting with `<`, `[`, `-`,
or the two-space description gap. A ` | ` between bare words separates alternatives, each its
own phrase (`home | setup | init-deep` yields three). Wrapped description lines (no `mhc `) are
ignored. Expected phrases at the end of this work: `install`, `remove`, `uninstall`, `update`,
`list`, `config`, `host`, `auth`, `doctor`, `ulw-loop`, `schedule`, `models discover`,
`senpi-install`, `import-omo`, `mini`, `memory`, `gateway`, `usage`, `home`, `setup`,
`init-deep`.

- T1.1 Given `help.txt`, when parsed with the rule above, then the set of phrases equals the
  command-word table exactly (no help word without a table entry, no table entry without a help
  line).
- T1.2 Given a copy of `help.txt` with one command line removed, when compared to the table,
  then the failure message names the missing phrase (one case per phrase).
- T1.3 (subprocess, pattern of `tests/memory_cli_shipped.rs`: `env!("CARGO_BIN_EXE_mhc")`, temp
  `HOME`, `MAHO_CODING_AGENT_DIR=<tmp>/agent`, `MAHO_MEMORY_HOME=<tmp>/memory`,
  `MNEMOPI_DATA_DIR=<tmp>/mnemopi`, `PI_OFFLINE=1`, every provider key variable from the
  help's environment list removed, stdin null). Given each parsed phrase, when
  `mhc <phrase> --help` runs, then: it exits 0; stdout contains `mhc <phrase>`; stdout differs
  from the stdout of `mhc --help` under the same environment; `<tmp>/agent/sessions` contains no
  `.jsonl` file afterwards. Wait for exit with a bounded deadline (child wait on a thread,
  `recv_timeout`), never a sleep.
- T1.4 (negative control, same harness) Given the word `no-such-command`, when
  `mhc no-such-command --help` runs, then its stdout equals `mhc --help` stdout. This proves T1.3
  can detect a fall-through.
- T1.5 Same as T1.3 with `-h`.

Real-surface check: `for c in install remove uninstall update list config host auth doctor
ulw-loop schedule "models discover" senpi-install import-omo mini memory gateway usage home setup
init-deep; do mhc $c --help | head -1; done` prints one `Usage: mhc <phrase>` line per command,
none of them `maho code - AI coding assistant ...`.

Ordering note: `ulw-loop` is B1 (owned by another spec). T1.3 fails on it until B1 lands, so land
this test with or after B1. Do not delete `ulw-loop` from help to get green.

---

## 2. B10 `mhc memory` in help

### Behaviour

`mhc memory <command>` is dispatched (HEAD `main.rs:177`, `main.rs:942-955`) to
`cli/long_term_memory.rs:153`, whose usage text (`long_term_memory.rs:15-40`) lists `status`,
`run-lane`, `search`, `remember`, `forget`, `update`, `search-sessions`, `prune`,
`import-legacy`, `mcp`. It is missing from `help.txt` and from the subcommand table in
`docs/cli.md`.

Restore:
- `help.txt`: a `Commands:` line `mhc memory <command>` with a short description naming
  long-term memory (inspect, search, remember/forget, import). Keep the column layout of the
  neighbouring lines.
- `docs/cli.md` subcommand table: one row for `mhc memory <command>` naming its subcommands
  and stating that `mhc memory help` prints the full usage.
- The MCP entry flags `--memory-mcp` / `--omo-memory-mcp` (`long_term_memory.rs:13`) stay
  unlisted: they are process entry flags for MCP hosts, not user commands.

### Tests

- T2.1 Given `help.txt`, when parsed (section 1), then `memory` is a phrase (covered by T1.1).
- T2.2 Given the T1.3 harness, when `mhc memory --help` runs, then stdout starts with
  `Usage: mhc memory` and lists `status` and `search` (covered by T1.3 plus these two
  substrings).

Real-surface check: `mhc --help | grep 'mhc memory'` prints the new line.

---

## 3. B7 `mhc senpi-install`

### What it did (pre-removal, `omo` build only)

`mhc senpi-install install|uninstall` registered or unregistered the OmO "Senpi companion
plugin" (the packed `omo-senpi` JavaScript plugin from an OmO source checkout) in the
`packages` list of the shared agent directory's `settings.json`, so the JavaScript Senpi/OmO
CLI loads it. It printed one JSON line describing the result. On install it also wrote a
Node launcher script at `~/.local/bin/omo`.

### Why the artifact is not in mhc and what that means

- The plugin is built by the OmO JavaScript repository (`packages/omo-senpi/plugin` in that
  checkout). This repository never built it, and mhc release packages do not contain it:
  `tools/package-native.mjs` stages only the `mhc` binary, sibling binaries and the
  `assets/omo-latest` skills overlay (its header comment, lines 2-46). So the command can only
  ever work for a user who has that plugin directory themselves; it must say so clearly when
  the directory is missing.
- The launcher never worked in mhc: it ran `node` with the *mhc native executable* as the
  script argument, which Node cannot execute. It could also overwrite or shadow a real `omo`
  command installed from npm. **Recommendation: do not restore the launcher.** Install reports
  `launcher_path: null`; uninstall still removes a launcher left by older mhc versions (see
  below), so the broken artifact gets cleaned up. Restoring the `packages` registration is the
  whole user-visible job.

### Behaviour to restore

Invocation: `mhc senpi-install <action>`.
- `--help`/`-h` (anywhere) prints usage (`Usage: mhc senpi-install install|uninstall`, the
  plugin-path rule and `OMO_SENPI_PLUGIN_PATH`), exit 0.
- Missing action, or an action other than `install`/`uninstall`: an error on stderr saying the
  action must be `install` or `uninstall`, exit 1, no file touched.

Inputs (interface facts):
- Plugin directory: environment variable `OMO_SENPI_PLUGIN_PATH` if set, else
  `<cwd>/packages/omo-senpi/plugin`. A relative value is resolved against the current
  directory. The string stored in settings is that resolved absolute path.
- Agent directory: `maho_core::config::get_agent_dir()` (HEAD `crates/maho-core/src/config.rs:170`;
  default `~/.omo/agent`). Settings file: `<agent dir>/settings.json`.

`install`:
1. Validate the plugin directory: it exists and holds a `package.json` whose `name` is
   `@code-yeongyu/omo-senpi`. If `runtime/ast-grep-mcp/manifest.json` exists in it, its
   `sha256` value must equal the lowercase hex SHA-256 of `runtime/ast-grep-mcp/cli.js`, and on
   Unix, if it has a numeric `mode`, the file's permission bits must equal it. Any failure is
   an error whose message names the plugin directory and what is missing or mismatched, and
   for a missing directory says the plugin comes from the OmO JavaScript distribution, is not
   shipped with mhc, and can be pointed at with `OMO_SENPI_PLUGIN_PATH`.
2. Read settings: a missing file is an empty object; a file that is not a JSON object is an
   error naming the path; a `packages` value that is not an array of strings is an error.
3. Rewrite `packages`, keeping order of the survivors:
   - drop exact duplicate strings (first occurrence wins);
   - drop entries that resolve (relative entries against the agent directory) to another
     directory whose `package.json` name is `@code-yeongyu/omo-senpi` (stale copies of the
     plugin); the entry equal to the plugin path is kept;
   - drop entries that resolve to `<cwd>/packages/pi-goal` or `<cwd>/packages/pi-webfetch`
     (sibling packages of the OmO checkout that would shadow tools the plugin provides);
   - append the plugin path if not present.
4. Write settings (see "settings write" below), all other keys unchanged.
5. Print one JSON line (below), exit 0.

`uninstall`:
1. No plugin validation (the directory may be gone).
2. Read settings as above; remove every `packages` entry exactly equal to the resolved plugin
   path string; `removed` is whether anything was removed.
3. Write settings.
4. If `<home>/.local/bin/omo` exists and its content contains the marker text
   `omo-local-launcher`, delete it; any other file at that path is left alone.
5. Print one JSON line, exit 0.

Settings write (both actions, always, even when nothing changed):
- Create the agent directory if missing.
- Back up first to `<settings path>.<unix seconds>.backup`; if that name exists, use
  `<settings path>.<unix seconds>-<n>.backup` with the smallest free `n` from 1. If there was
  no settings file, the backup contains `{}` and a newline.
- Write the new object as pretty-printed JSON plus a trailing newline to a temporary file in
  the same directory, then rename it over `settings.json` (atomic replace).

Result line (interface fact: scripts parse it; snake_case keys exactly):
- success: `ok` (true), `action` (`"install"` or `"uninstall"`), `agent_dir`, `settings_path`,
  `plugin_path`, `launcher_path` (always `null` now), `changed` (settings object differs from
  before), `backup_path`, `removed` (`null` for install, boolean for uninstall).
- failure after a valid action: `{"ok":false,"error":"<message>"}` on stdout.
  **Deliberate change:** exit 1 (the old command exited 0 on this path, which hid failures from
  scripts). See open question 1.

mhc's own startup must not fail because this entry is in the shared `packages` list (the
plugin's JavaScript extensions have no runtime in mhc; mhc has no TypeScript bridge).

### Where

- New module `crates/maho-cli/src/cli/companion_plugin.rs` (neutral name; the CLI word stays
  `senpi-install`). `serde_json` and `sha2` are already workspace dependencies of `maho-cli`
  (check `crates/maho-cli/Cargo.toml` before adding).
- Dispatch in `main.rs` next to `run_memory_entry` (`main.rs:177`), before
  `root_metadata_output`.
- Update `docs/cli.md` row (HEAD line 32: drop "for editor integration", say it registers the
  OmO JavaScript plugin in the shared settings and that the plugin is not shipped with mhc),
  `docs/MIT-PROFILE.md:343` (now claims "not available in this build"), and
  `crates/maho-cli/AGENTS.md:9`.

### Tests (unit tests in the module with temp dirs; one subprocess test)

- T3.1 Given settings `{"editor":"vim","packages":["alpha","alpha"]}` and a valid plugin dir, when
  install runs, then `packages` is `["alpha", <plugin>]`, `editor` is unchanged, `changed` is
  true, a backup exists holding the original bytes.
- T3.2 Given install already done, when install runs again, then `packages` is unchanged,
  `changed` is false, and a second backup with a distinct name exists.
- T3.3 Given `packages` contains a relative entry pointing at another directory whose
  `package.json` name is `@code-yeongyu/omo-senpi`, when install runs, then that entry is gone
  and the plugin path is present once.
- T3.4 Given `packages` contains `<cwd>/packages/pi-goal`, when install runs, then it is removed.
- T3.5 Given no plugin directory, when install runs, then stdout is
  `{"ok":false,...}` with an error naming the path and `OMO_SENPI_PLUGIN_PATH`, exit 1, and
  `settings.json` is byte-identical (or still absent).
- T3.6 Given a plugin dir whose `package.json` name is something else, when install runs, then
  it fails as in T3.5.
- T3.7 Given a manifest whose `sha256` does not match `cli.js`, when install runs, then it fails
  naming the mismatch.
- T3.8 Given `settings.json` containing `[]`, when install runs, then it fails naming the path.
- T3.9 Given `packages: [1]`, when install or uninstall runs, then it fails.
- T3.10 Given no settings file, when install runs, then the backup contains `{}` and the new
  file has only `packages`.
- T3.11 Given an installed plugin, when uninstall runs, then the entry is gone, `removed` is
  true, other entries keep their order; a second uninstall reports `removed: false`.
- T3.12 Given `<home>/.local/bin/omo` containing the marker text, when uninstall runs, then it
  is deleted; given a file without the marker, then it is kept.
- T3.13 Given install, then the result's `launcher_path` is `null` and no file is created under
  `<home>/.local/bin`.
- T3.14 (subprocess) Given no action, when `mhc senpi-install` runs, then exit 1 and stderr names
  `install` and `uninstall`; given `mhc senpi-install frob`, the same.
- T3.15 Given a successful install, when the agent directory is listed, then no temporary file
  from the write is left beside `settings.json` (write-then-rename completed).

Real-surface check (temp agent dir):
`MAHO_CODING_AGENT_DIR=/tmp/a OMO_SENPI_PLUGIN_PATH=/path/to/plugin mhc senpi-install install`
prints one JSON line with `"ok":true`; `cat /tmp/a/settings.json` shows the path in `packages`;
`mhc list` under the same env runs without error; `mhc senpi-install uninstall` prints
`"removed":true`.

---

## 4. B8 `mhc import-omo`

### Behaviour to restore

Copies a senpi/OmO agent directory's configuration, credentials and sessions into mhc's agent
directory. This was a senpi command; mhc kept it with one safety change (default no-op). Since
mhc already reads `~/.omo/agent`, the default form is a no-op that says so.

Invocation: `mhc import-omo [--from <directory>] [--force]` (this usage line is an interface
fact; it was the old help line).
- `--help`/`-h`: print the usage line plus one line saying `--force` overwrites existing
  destination entries; exit 0.
- `--from` without a value: error saying it needs a directory, exit 1.
- Any other argument: error naming the unknown import option, exit 1.

Paths:
- Source: `--from <directory>` if given, else `<HOME>/.omo/agent` where HOME is `$HOME`, else
  `%USERPROFILE%`; neither set is an error.
- Destination: `maho_core::config::get_agent_dir()` (HEAD `config.rs:170`).

Default no-op: when `--from` was not given and source and destination are the same path
(literally, or after canonicalising both), print one line saying mhc already reads
`~/.omo/agent` directly, nothing was imported, and `--from <dir>` imports from elsewhere; exit 0;
touch nothing. (When `MAHO_CODING_AGENT_DIR` points elsewhere, the default form really copies
`~/.omo/agent` into it.)

Entries copied (relative to the source; interface facts): `settings.json`, `models.json`,
`keybindings.json`, `auth.json`, `sessions` (directory, recursive), and for each linked user
extension port id in `maho_cli::cli::extension_registry::user_extensions()` (HEAD
`cli/extension_registry.rs:733`): `extensions/<id>.ts`, `extensions/<id>.js`,
`extensions/<id>` (directory). Nothing else under `extensions/` is copied (mhc writes its own
shims and cannot run other scripts). Entries absent in the source are skipped silently.

Rules, checked before anything is written:
1. The source must be an existing directory, else an error saying it does not exist.
2. Source and destination must not contain one another (compare the canonical source with the
   absolute destination; a destination that does not exist yet is made absolute through its
   nearest existing ancestor). Error otherwise.
3. Symbolic links are refused anywhere: a symlink in the source tree, a symlink at a destination
   file path, or a destination directory that is a symlink. Only regular files and directories
   are accepted; anything else (fifo, socket, device) is an error.
4. Without `--force`: if any copied entry exists in both source and destination, fail with an
   error naming the first such entry and suggesting `--force`; nothing is copied.

Copying:
- Each file is created with create-new semantics (never follows or truncates an existing file);
  with `--force`, an existing destination file is removed first. On Unix new files get mode
  `0600` (they hold credentials and transcripts). Parent directories are created as needed;
  copied directory entries exist in the destination even when empty.
- Success output: one line `Imported <N> entries into <destination>`, where N counts the
  top-level entries from the list above that existed in the source; exit 0.
- Any error: message on stderr, exit 1 (the normal `main` error path).

### Where

- New module `crates/maho-cli/src/cli/agent_dir_import.rs` (neutral name), dispatched in
  `main.rs` next to `run_memory_entry` (`main.rs:177`), before `root_metadata_output`.
- `help.txt`: restore the two-line entry `mhc import-omo [--from <dir>] [--force]` with a
  description saying it imports config, auth and sessions from an OmO agent directory.
- `docs/cli.md`: one row with the no-op default explained.

### Tests (temp dirs; unit tests on the copy function, subprocess for the CLI)

- T4.1 Given a source with `settings.json`, `auth.json`, `sessions/a/b.jsonl` and an empty
  destination, when importing, then all three files exist with equal bytes, the returned list
  is `settings.json`, `auth.json`, `sessions`, and on Unix every new file is mode `0600`.
- T4.2 Given the destination already has `settings.json`, when importing without force, then
  the error names `settings.json` and mentions `--force`, and no file (including the
  non-conflicting `auth.json`) was written.
- T4.3 Same with force: the destination file now has the source bytes.
- T4.4 Given `extensions/<id>.js` for a registered user port id and `extensions/other.js`, when
  importing, then the first is copied and the second is not.
- T4.5 Given a symlink inside `sessions/`, when importing, then it fails and nothing is written.
- T4.6 Given the destination is a symlink, or a destination file path is a symlink, when
  importing (with force), then it fails.
- T4.7 Given destination inside source (or source inside destination), when importing, then it
  fails.
- T4.8 Given a missing source, when importing, then it fails saying the directory does not exist.
- T4.9 (Unix) Given a fifo at `sessions/x`, when importing, then it fails.
- T4.10 (subprocess) Given `HOME=<tmp>` and `MAHO_CODING_AGENT_DIR` unset (agent dir resolves to
  `<tmp>/.omo/agent`), when `mhc import-omo` runs, then exit 0, stdout is the no-op line, and
  the directory is unchanged.
- T4.11 (subprocess) `mhc import-omo --from` exits 1; `mhc import-omo --bogus` exits 1 naming
  `--bogus`; `mhc import-omo --help` exits 0 with the usage line.
- T4.12 (subprocess) Given `--from <tmp>/src` with `settings.json` and
  `MAHO_CODING_AGENT_DIR=<tmp>/dst`, when run, then stdout is
  `Imported 1 entries into <tmp>/dst` (canonical form of the path as printed by the
  implementation; assert the prefix and the count).

Real-surface check: `mhc import-omo` prints the no-op line;
`MAHO_CODING_AGENT_DIR=/tmp/x mhc import-omo --from ~/.omo/agent` reports the entry count and
`ls -l /tmp/x` shows `0600` files.

---

## 5. B9 `mhc mini` and the internal process roles

### Facts

- `mhc mini` was a senpi port (senpi `packages/coding-agent/src/experimental/mini/`), listed in
  the old help as an experimental minimal TUI client and dispatched in both build profiles. It
  was MIT code: the pre-removal files `crates/maho-cli/src/experimental/**` and
  `crates/maho-cli/src/cli/experimental/**` carry "Port of senpi ..." headers, import no OmO
  crate (grep for `omo` in both trees finds nothing), and never appeared in any clean-room
  forbidden manifest. They were deleted with the removal anyway.
- HEAD keeps the role plumbing but not the roles: `src/internal_process.rs:4-25` still parses
  `__PI_INTERNAL_SPAWN` values `coordinator`, `server`, `session-worker`,
  `rpc-session-worker`, and `spawn_internal_process` can still emit them
  (`internal_process.rs:76-109`), while `main.rs:221-233` answers the first three with
  "Unsupported internal process role". Tests still exercise them
  (`tests/internal_process.rs:17,49,71-72`, `tests/lane38_process_boundary_probe.rs:106-108`).

### Recommendation

Restore, do not delete: the feature is MIT, the owner rule is never drop a feature, and the
role plumbing is already in HEAD. Deleting the three variants is the fallback only if the owner
overrides (open question 3).

### Behaviour to restore (from senpi's `experimental/mini/README.md` and the MIT port)

- `mhc mini [--continue|-c]`. Any other argument: error naming it, exit 1. `--help`/`-h`:
  usage, exit 0 (section 1).
- Topology: presentation processes (TUIs) talk to one server over a Unix socket at
  `<agent dir>/experimental/mini.sock`; the server answers session-catalog calls itself and
  forwards everything else to one worker child process per session.
- The first `mhc mini` spawns the server detached through `spawn_internal_process` with role
  `server` and positional arguments `<socket path> <sessions root>`; the server spawns workers
  with role `session-worker`. A server started with fewer than two non-empty arguments fails
  with an error saying it needs both.
- `--continue` attaches to the newest session for the current directory; two `mhc mini`
  presentations on the same session see the same live transcript.
- When a session's last presentation disconnects the server stops that worker; the server
  exits about ten seconds after the last presentation leaves. A replacement worker resumes an
  open durable operation from its last recovery state.
- Role `coordinator`: two positional socket paths (public, control); missing either is an error
  naming both; it runs until SIGINT/SIGTERM. It had no public CLI word in mhc before and gets
  none now.
- Non-Unix platforms: `mhc mini`, the server and the worker roles print an error saying the
  Unix socket transport is required, exit 1; the coordinator says its named-pipe transport is
  not ported.
- `help.txt`: restore `mhc mini [--continue]` with a description marking it experimental.

### Where

- Restore the MIT files from the pre-removal tree: `src/experimental/**`,
  `src/cli/experimental/**`, their `lib.rs` module lines, and the test files
  `mini_entry.rs`, `mini_presentation.rs`, `mini_protocol.rs`, `mini_rpc.rs`, `mini_server.rs`,
  `mini_session.rs`, `mini_transport.rs`, `mini_worker.rs`, `coordinator.rs`,
  `coordinator_entry.rs`, `experimental_commands.rs`, `micro_lock_loss.rs`,
  `micro_lock_loss_tool.rs`, `radius_auth.rs`, `radius_relay.rs`, `radius_relay_host.rs`.
  Alternatively re-port from the senpi checkout at `SENPI_PIN` (`tools/golden/pin.mjs`).
- One role module only: the old `experimental/process.rs` now lives at
  `src/internal_process.rs`; point the restored code at `crate::internal_process` and do not
  bring back a second copy.
- `main.rs:221-233`: route `Coordinator`, `Server`, `SessionWorker` to their entry functions
  instead of the error; add `Some("mini")` dispatch (before `root_metadata_output` so its
  `--help` is its own).
- The removal commit also carried code-review fixes in non-OmO crates; adapt the restored files
  to HEAD's `maho-agent` harness (`crates/maho-agent/src/harness/pico3` exists at HEAD),
  `maho-server`, `maho-chord`, `maho-tui` and `maho-interactive` APIs rather than reverting
  those crates.

### Tests

- The restored test files above, passing against HEAD APIs.
- T5.1 Given `__PI_INTERNAL_SPAWN=server` and no arguments, when the binary starts, then it
  exits 1 with the needs-both-arguments error, not "Unsupported internal process role".
- T5.2 Given `__PI_INTERNAL_SPAWN=coordinator` and one argument, then the error names both
  socket paths.
- T5.3 Given `mhc mini --bogus`, then exit 1 naming `--bogus`.
- T5.4 (Unix, subprocess, temp agent dir) Given `mhc mini` is started in a PTY, when the
  presentation is up, then `<agent dir>/experimental/mini.sock` exists; when the presentation
  is closed, then the server process exits within a bounded deadline (await its exit; no sleep).
- T5.5 Existing `tests/internal_process.rs` and `tests/lane38_process_boundary_probe.rs` keep
  passing unchanged.

Real-surface check: in a terminal, `mhc mini` opens the minimal TUI; in a second terminal in the
same directory `mhc mini --continue` attaches and shows the same transcript live; after closing
both, `ls ~/.omo/agent/experimental/` no longer lists a live socket within about ten seconds.

---

## Leak self-check

- [x] No fenced code block from the SUL tree; the spec has no code blocks at all, only inline
      shell commands.
- [x] No sentence translates a SUL comment, doc comment or prompt. The `senpi-install`
      behaviour is described from its observable effects (settings diff, backup files, JSON
      keys); its artifact file list, brand JSON and launcher script are not reproduced.
- [x] Lists that look like tables are interface facts: JSON result keys, environment names
      (`OMO_SENPI_PLUGIN_PATH`, `__PI_INTERNAL_SPAWN`, `MAHO_CODING_AGENT_DIR`), role values,
      the package name `@code-yeongyu/omo-senpi`, the launcher marker text, file names copied by
      import, help usage lines.
- [x] New identifiers are neutral (`command_words`, `companion_plugin`, `agent_dir_import`);
      OmO-named words appear only as existing CLI words and on-disk names.
- [x] OmO-original features: `senpi-install` is specified at the repository owner's explicit
      instruction (never drop a feature); no prompt text or persona content is involved.

## Open questions

1. `senpi-install` failure exit code: this spec changes it from 0 to 1 while keeping the JSON
   failure line. Keep 0 instead if any known script relies on it.
2. Should `senpi-install install` refuse when the agent directory is mhc's own default
   (`~/.omo/agent`) because the entry also lands in mhc's `packages` list? The spec allows it
   (old behaviour) and only requires mhc startup to tolerate the entry.
3. `mhc mini`: confirm restore (recommended) over deleting the dead role variants. Restoring
   brings back roughly 11k lines of experimental code and its tests.
4. Landing order with B1: T1.3 requires `mhc ulw-loop --help` to work; confirm B1 lands first
   or in the same change.

## Leak review (2026-12-10)

Reviewer: clean-room spec reviewer (separate session from the writer). Compared against the
pre-removal `crates/maho-cli/src/{senpi_install.rs,import_omo.rs,main.rs}`, its `tests/` and the
old help text. Owner exception applied: CLI words, flags, env names, JSON result keys, the package
name, the launcher marker text and copied file names are interface facts. Owner decision: §5
(`mhc mini` and the internal roles) is out of scope for implementation; it was still reviewed.

| Checklist item | Result |
| --- | --- |
| No fenced code block from the SUL tree | pass (no fenced code) |
| No translation/paraphrase of SUL comments, doc comments or prompts | pass (the old launcher script, brand JSON and messages are not reproduced; behaviour is described by effects; error texts are specified by facts) |
| No SUL constant table mirrored row-for-row unless marked | pass (the `senpi-install` shadow list `packages/pi-goal`, `packages/pi-webfetch` and the backup name pattern `<settings>.<unix seconds>[-<n>].backup` match the old code but are on-disk/settings behaviour visible to users and are stated as interface facts in context; §5 names MIT senpi-port files, not SUL) |
| No SUL test vectors reused as test values | **fixed**: T3.1 used `{"theme":"dark","packages":["keep","keep"]}`, the settings fixture of the old `senpi-install` unit test; replaced with `{"editor":"vim","packages":["alpha","alpha"]}`. Import tests (T4.x) do not reuse old fixtures. |
| No proposed identifier is an OmO-internal name | pass (`command_words`, `companion_plugin`, `agent_dir_import`; the old modules were `senpi_install`/`import_omo`) |
| OmO-original features | `senpi-install` present by owner exception only |

Changes made: T3.1 test values only.
