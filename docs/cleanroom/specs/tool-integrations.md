# Tool and integration regressions (E1, E3, E6–E15, D13)

Clean-room specification for restoring tool and integration behaviour that the default build lost
when the omo profile was removed. Written from: the defect list (`omo-removal-regressions.md`
section E and item D13), the tools/integrations audit, the current MIT tree (cited as
`HEAD path:line`), MIT crates already in the tree (`crates/desktop/*`, `maho-comment-checker`,
`maho-ext-pi-comment-checker`, `maho-core::subscription_limits`, `maho-gateway`, `maho-lsp`,
`maho-ast-grep`, `maho-codemode`), public third-party release pages (comment-checker, ast-grep),
and the SUL tree read for understanding only. No SUL code, comment, prompt or table is
reproduced; values marked **interface fact** are reproduced because users, skills, scripts,
apps or on-disk files depend on them.

Owner decision for this file (overrides README rules 3/4): every listed feature is specified even
when it originated in OmO. Externally visible names stay verbatim; internal identifiers are
neutral and are only suggestions.

E4 and E5 (LSP user config path and project-command trust) are not covered here. E4 was already
fixed in HEAD. E5 is specified in `lsp.md` D5: a project config never sets a server `command`
or `env`, is ignored apart from `disabled` until the project is trusted, and a project's
`node_modules/.bin` supplies server programs (and, per `post-edit-format.md` §3, formatters)
only for a trusted project.

| Id | Defect | Section | Recommendation |
| --- | --- | --- | --- |
| E1 | Default post-edit comment checker gone, binary never provisioned | [1](#1-e1-default-post-edit-comment-checker) | restore |
| E3 | `sg` (ast-grep) not auto-provisioned | [2](#2-e3-ast-grep-binary-provisioning) | restore |
| E6 | LSP flags, search exposure, hook status gone | [3](#3-e6-lsp-switches-search-exposure-hook-status) | restore |
| E7 | Native computer use on the shipped desktop engine gone | [4](#4-e7-native-computer-use) | restore as a `native` backend of the existing `computer` tool, plus `/computer` and `computer_actions` |
| E8 | `omo_browser_bridge` tool, `omo.browser.state` / `omo.browser.stop` gone | [5](#5-e8-browser-skill-bridge) | restore |
| E9 | `omo_desktop_toolkit`, `omo.toolkit.request` / `omo.toolkit.grant`, `omo_toolkits` gone | [6](#6-e9-app-hosted-toolkits) | restore |
| E10 | git-master commit attribution gone, `git_master.*` inert | [7](#7-e10-git-master-commit-attribution) | restore with neutral default texts |
| E11 | Side panel memory and usage sections never render | [8](#8-e11-side-panel-memory-and-usage-readers) | restore (wire readers) |
| E12 | 17 `thread_*` tools gone | [9](#9-e12-thread-tools) | restore in three stages on the file-store gateway |
| E13 | Gateway rules not injected per `gateway.scopes` | [10](#10-e13-gateway-rules-injection) | restore |
| E14 | `lsp-daemon` alias has no `mcp` mode | [11](#11-e14-lsp-over-mcp-mode-and-the-lsp-daemon-alias) | restore |
| E15 | `PYTHONPYCACHEPREFIX` for shell children gone | [12](#12-e15-python-bytecode-redirect-for-shell-children) | restore |
| D13 | Eval `process.exit` guard gone | [13](#13-d13-processexit-guard-in-javascript-cells) | restore inside the JS kernel, not as a tool |

Common rules for every section:

- **Registration.** Each new behaviour is a builtin factory in
  `mit_config_factories()` (`HEAD crates/maho-cli/src/cli/default_extensions.rs:112-165`) or an
  addition to an extension already listed there. Factory ids are given per section.
- **Status/hook texts** carry no product brand other than mhc and no "(OmO)" prefix. They are
  written fresh by the implementer; only the facts listed are required.
- **Offline mode.** Every network download in this file is skipped when the process runs offline
  (`PI_OFFLINE=1`, set by `HEAD crates/maho-cli/src/cli/setup.rs:24-27`); the feature then
  behaves as "binary not available".
- **Tests** follow the repository rules: no fixed sleeps, async waits subscribe to the exact
  signal with a bounded timeout, network is replaced by a local fake server or an injected fetch
  function, never the real internet.

---

## 1. E1 Default post-edit comment checker

### 1.1 Behaviour to restore

After every **successful** `edit`, `write` or `apply_patch` tool result (also the aliases the MIT
port already recognises: `Edit`, `Write`, `MultiEdit`, case-insensitive), the agent receives
feedback about comments it added, produced by the external `comment-checker` program, appended
to that same tool result. This runs in the default build with no package installed.

- Skip when the tool result is an error, when its text is a tool failure message
  (`maho-ext-pi-comment-checker` already decides this), or when no target path can be found.
- One check per changed file. For `apply_patch`, every added or updated file is checked
  (deleted files are skipped; a move is checked at its destination). Request extraction already
  exists: `HEAD crates/extensions/maho-ext-pi-comment-checker/src/core.rs:37-155` and
  `crates/maho-comment-checker/src/hook.rs` (hook JSON shape). Reuse them, do not copy.
- **Per-turn dedupe:** once a file has received comment feedback during a turn, later results in
  the same turn that touch that file do not check it again. The set resets at each turn start.
- **Program invocation:** `<binary> check`, hook JSON on stdin, 30 s timeout. Exit 0 = clean (no
  output). Exit 2 = comments found, message = stderr (CRLF/CR normalised to LF, trimmed; stdout
  when stderr is empty). Timeout = treated as clean; the process is killed. Any other exit code,
  or failure to start = checker failure (see 1.4). The MIT runner
  (`HEAD maho-ext-pi-comment-checker/src/cli.rs:92-230`) already implements these mappings and
  the bounded output reading; reuse it.
- **Feedback block:** for each file with comments, one text content block is appended to the
  tool result. Required facts: it names the absolute path of the file and contains the checker
  message verbatim after a line break. Wording of the lead-in is the implementer's.
- **Hook status:** while checks run, the host's tool-hook status line
  (`ExtensionContext::update_tool_hook_status`, `HEAD crates/maho-ext-api/src/types.rs:2544`;
  the host fills it at `crates/maho-ext-host/src/runner.rs:3295`) shows a short text saying
  comments are being checked. No brand prefix.

### 1.2 Binary resolution (first hit wins)

1. `COMMENT_CHECKER_BINARY` (**interface fact**, current MIT override,
   `HEAD crates/maho-comment-checker/src/binary.rs:7`) when it names an existing file.
2. `OMO_COMMENT_CHECKER_BIN` (**interface fact**, legacy override users may have set) when it is
   an absolute path to an existing file.
3. A packaged sibling `comment-checker` (`comment-checker.exe` on Windows) in the directory of the
   running `mhc` executable.
4. The npm package lookup already in `maho-comment-checker::resolve_package_binary`, started from
   the executable's directory.
5. `PATH`.
6. The managed copy (1.3) when present **and** its version marker matches the pinned version.
7. Legacy cache, read-only: `$XDG_CACHE_HOME/oh-my-opencode/bin/comment-checker`
   (default `~/.cache/...`), or `%LOCALAPPDATA%\oh-my-opencode\bin\comment-checker.exe` on
   Windows (**interface fact**: directory existing users already have), accepted only when the
   `comment-checker.version` marker beside it holds the pinned version.
8. Otherwise download (1.3).

Resolution and download happen at most once per session and are single-flight: concurrent tool
results wait for the one in-progress attempt instead of starting another.

### 1.3 Managed download

- Pinned release **0.8.0** of the public project `code-yeongyu/go-claude-code-comment-checker`
  (**interface fact**, third-party release). URL:
  `https://github.com/code-yeongyu/go-claude-code-comment-checker/releases/download/v<version>/<asset>`.
- Asset name `comment-checker_v<version>_<os>_<arch>.<ext>` where
  - `<os>`: `darwin`, `linux`, `windows`; `<arch>`: `arm64`, `amd64`;
  - `<ext>`: `zip` on Windows, `tar.gz` elsewhere;
  - supported hosts: macOS arm64/x64, Linux arm64/x64, Windows x64. Other hosts: no download, a
    single diagnostic line, checker off for the session.
- Destination: `~/.omo/runtime/comment-checker/<platform>-<arch>/` (platform `linux|darwin|win32`,
  arch `x64|arm64`, the same slug style as the ast-grep runtime directory in section 2). After a
  successful extraction write `comment-checker.version` (**interface fact** marker name, shared
  with the legacy cache) containing the version and a newline; a missing or different marker
  means the copy is stale and is replaced.
- Extraction must refuse archive entries that escape the destination (absolute paths, `..`,
  links pointing outside); `__MACOSX/` entries are ignored. Set mode 0755 on Unix. The downloaded
  archive is removed afterwards, success or failure.
- HTTP non-2xx, I/O or extraction errors: one warning diagnostic naming the URL and the error;
  the checker is off for the session.
- This supersedes `sensitive-output.md` D3 ("no cache directory"); update that note when this
  lands.

### 1.4 Failure handling

- No binary after 1.2/1.3: the checker is inert for the session; one diagnostic line (logged once).
- Checker failure (1.1): the checker is inert for the rest of the session and the user sees one
  warning notification that says so and includes the cause (exit code, or "did not start"), the
  first line of stderr when non-empty, and the binary path.

### 1.5 Where it goes

- New builtin factory id `comment-checker` in `mit_config_factories()`.
- Build it from `maho-comment-checker` (binary lookup, hook JSON) and the request/runner modules
  of `maho-ext-pi-comment-checker`; add the download/cache module (1.3) to
  `maho-comment-checker` (suggested module name `provision`).
- **No double run:** when the user-installed `pi-comment-checker` port is active
  (`installed_user_extension_ids`, `HEAD crates/maho-cli/src/cli/extension_registry.rs:808-822`
  returns `pi-comment-checker`), the builtin registers nothing.
- Off switch: see Open question 1.
- Packaging (`tools/package-native.mjs`) does **not** have to stage the binary; step 3 of 1.2
  only lets a packager do so.

### 1.6 Tests (given / when / then)

1. Given a fake checker script that exits 2 and writes `C1` to stderr, when a successful `write`
   of `a.rs` produces a tool result, then the result gains one extra text block containing the
   absolute path of `a.rs` and `C1`.
2. Given the same fake, when two `edit` results for `a.rs` arrive in one turn, then only the first
   gains feedback; after a new turn starts, the next edit gains feedback again.
3. Given a fake that exits 0, then the result is unchanged.
4. Given a fake that exits 7 with stderr `boom\nmore`, when an edit result arrives, then the result
   is unchanged, one warning notification mentions `7`, `boom` and the binary path, and a second
   edit result does not start the program again (count spawns via a marker file).
5. Given an `apply_patch` result adding `x.ts` and deleting `y.ts`, then only `x.ts` is checked.
6. Given an error tool result, then the program is never started.
7. Given no binary anywhere and an injected fetch serving a valid fake `tar.gz`, when the first
   edit result arrives, then the binary is extracted into the runtime directory, the marker holds
   `0.8.0`, and the check runs; given the marker says `0.7.0`, the copy is replaced.
8. Given two edit results arriving concurrently with no binary, then the injected fetch is called
   exactly once.
9. Given an archive whose entry is `../evil`, then nothing is written outside the destination
   and the checker is off for the session.
10. Given `pi-comment-checker` is installed, then the builtin registers no handler (inspect the
    registered handler list).
11. Given `PI_OFFLINE=1` and no binary, then no fetch happens.

Real-surface check: in a scratch repo, `mhc -p "add a file hello.py with a function and a comment on every line"`
with no `comment-checker` on PATH; then confirm
`~/.omo/runtime/comment-checker/<platform>-<arch>/comment-checker.version` exists and the
session transcript (`mhc --resume` view or session JSONL) shows the appended comment feedback
on the `write` result. In the TUI, the tool-hook status briefly shows the comment-checking text.

---

## 2. E3 ast-grep binary provisioning

### 2.1 Behaviour to restore

On session start, if no usable ast-grep program resolves, mhc downloads a pinned ast-grep release
in the background into the directory the resolver already probes:
`~/.omo/runtime/ast-grep/<platform>-<arch>/` (**interface fact**;
`HEAD crates/maho-ast-grep/src/resolve.rs:103-112` probes `ast-grep` then `sg` there).

- Trigger: `SessionStart`. At most one attempt per target directory per process (subagents and
  resumed sessions in the same process do not repeat it). The session start handler returns at
  once; probing and downloading run off the session's critical path (a background thread or
  task).
- Skip when any candidate of `Toolchain::candidates()` passes `probe`
  (`HEAD resolve.rs:98-124, 182-...`): override env `OMO_AST_GREP_SG_PATH`, managed dir, `PATH`,
  Homebrew dirs.
- Skip when offline.
- Release: ast-grep **0.43.0** (**interface fact**, public MIT project `ast-grep/ast-grep`),
  `https://github.com/ast-grep/ast-grep/releases/download/<version>/app-<triple>.zip`, triples:

  | slug | triple |
  | --- | --- |
  | `darwin-arm64` | `aarch64-apple-darwin` |
  | `darwin-x64` | `x86_64-apple-darwin` |
  | `linux-arm64` | `aarch64-unknown-linux-gnu` |
  | `linux-x64` | `x86_64-unknown-linux-gnu` |
  | `win32-arm64` | `aarch64-pc-windows-msvc` |
  | `win32-x64` | `x86_64-pc-windows-msvc` |

  Other slugs: one diagnostic, no download.
- **Integrity:** the SHA-256 of every asset is pinned in the source. The implementer computes the
  six values from the official 0.43.0 release assets (or the release's published checksums) and
  pins them; a mismatch aborts the install with a diagnostic naming the asset file, the expected
  and the actual digest.
- Install: from the zip take the entry whose base name is `ast-grep` (`ast-grep.exe` on Windows),
  else `sg` (`sg.exe`); write it to a temporary file in the target directory, set 0755 on Unix,
  then rename it to `sg` (`sg.exe`) in the target directory. Zip64 or unsupported compression
  methods are errors. No other archive entries are written.
- Errors never fail the session: one diagnostic line `ast-grep: ...` naming what failed.
- `mhc doctor` reporting of ast-grep belongs to D14 and is not specified here.

### 2.2 Where it goes

`crates/maho-ast-grep`: a new module (suggested `provision`) plus a `SessionStart` handler added
in `AstGrepExtension::register` (`HEAD crates/maho-ast-grep/src/extension.rs:71`). Reuse
`Toolchain`, `node_platform`, `node_arch`, `probe` from `resolve.rs`. The download function takes
an injected fetcher so tests use a fake.

### 2.3 Tests

1. Given an empty HOME and PATH and an injected fetch returning a zip with `ast-grep` and a
   matching pinned digest (test-only pin table), when a session starts, then
   `<home>/.omo/runtime/ast-grep/<slug>/sg` exists with mode 0755 (Unix) and the next
   `Toolchain::candidates()` probe finds it.
2. Given a digest mismatch, then no file is left in the target directory and one diagnostic names
   both digests.
3. Given `OMO_AST_GREP_SG_PATH` points at a working fake, then the fetcher is never called.
4. Given two session starts in one process, then the fetcher is called once.
5. Given a zip without `ast-grep`/`sg`, then nothing is installed and a diagnostic says so.
6. Given offline mode, then the fetcher is never called.

Real-surface check: with `sg`/`ast-grep` absent from PATH, start `mhc` once, wait for the file
`~/.omo/runtime/ast-grep/<slug>/sg` (use a file-create watch, not a sleep), then
`~/.omo/runtime/ast-grep/<slug>/sg --version` prints `ast-grep 0.43.0`, and an
`mcp_ast_grep_search` call in a new session no longer returns `BINARY_NOT_FOUND`.

---

## 3. E6 LSP switches, search exposure, hook status

### 3.1 Behaviour to restore

1. **Extension flags** (**interface facts**, registered by the LSP extension so they show in
   `mhc --help` extension flags and are accepted on the command line):
   - `omo-senpi-lsp-tools-enabled` — boolean, default `true`. When false the LSP extension
     registers **nothing else**: no tools, no post-edit hook, no status, no `/lsp` command
     handlers that start servers. (The flags themselves stay registered.)
   - `omo-senpi-lsp-post-edit-diagnostics-enabled` — boolean, default `true`. When false the six
     tools stay but the post-edit diagnostics hook is not installed.
   - False is recognised from a boolean `false` and from the string forms `false`, `0`, `off`,
     `no` (case-insensitive), because the CLI parser stores `--name=value` and `--name value` as
     strings (`HEAD crates/maho-cli/src/cli/args.rs:464-481`).
2. **Search exposure.** The six LSP tools (`lsp_diagnostics`, `lsp_goto_definition`,
   `lsp_find_references`, `lsp_symbols`, `lsp_prepare_rename`, `lsp_rename`, names unchanged) are
   registered with `ToolExposure::Search`, lazy activation allowed, search group `lsp`, and
   search keywords per tool written by the implementer (each list must at least contain the
   words a user would use for that operation, e.g. diagnostics/errors/type check for
   `lsp_diagnostics`; definition/jump for goto; references/usages; symbols/outline; rename).
   They are then not resident in every request's tool list but are found and activated through
   the tool-search mechanism (`maho-ext-tool-search`).
   When no tool-search/eval host is active in the session (both extensions disabled), the tools
   fall back to direct exposure so they stay usable; the existing exposure resolution in the
   host decides this, the LSP extension only declares Search.
3. **Hook status.** While the post-edit diagnostics hook runs for a mutation, the tool-hook status
   shows a short text saying LSP diagnostics are being checked (same mechanism as 1.1).

### 3.2 Where it goes

`crates/maho-lsp/src/extension.rs`: `LspExtension::register` (`HEAD :366-447`) gains the flag
registration and early return; `tool_definitions` (`HEAD :177`) sets exposure/keywords; the
post-edit handler (`HEAD :397-437`) calls `update_tool_hook_status` before running the chain.
`LspExtension::from_env` keeps `post_edit_diagnostics: true` as the default; the flag can only
turn it off.

### 3.3 Tests

1. Given no flags, then the six tools are registered with exposure Search, group `lsp`, a
   non-empty keyword list each, and a ToolResult handler is installed.
2. Given `omo-senpi-lsp-tools-enabled` = Boolean(false), then exactly the two flags are
   registered and no tools or handlers.
3. Given the same flag as String("false"), String("0"), String("OFF"), then the same as 2.
4. Given `omo-senpi-lsp-post-edit-diagnostics-enabled` = String("false"), then the six tools
   exist and no ToolResult handler is installed.
5. Given a write result and a fake status updater, then the updater receives one non-empty text
   before the diagnostics chain runs (record call order).

Real-surface check: `mhc --help` lists both flags; `mhc --omo-senpi-lsp-tools-enabled=false -p "list your tools"`
does not mention any `lsp_*` tool; in a normal TUI session the system prompt's direct tool list
(`/tools` or exported session) no longer contains the six LSP schemas, and asking "find
references of X" activates them via tool search.

---

## 4. E7 Native computer use

### 4.1 Decision

HEAD already has a `computer` tool in `maho-browser` with discrete actions and the backends
`browser` and `desktop` (Python + `cua` daemon) (`HEAD crates/maho-browser/src/extension.rs:39`,
spec `browser-tools.md` "`computer` tool"). The shipped MIT engine `senpi-desktop-engine`
(`crates/desktop/senpi-desktop-engine`, packaged as a required sibling by
`tools/package-native.mjs:113-118, 543-549`) is unused.

Recommendation: **do not** reintroduce a second, differently shaped `computer` tool. Restore
native computer use as a third backend, `native`, of the existing `computer` tool, driven by the
shipped engine, and restore the user-facing pieces around it: `/computer`, the `computer.*`
config, the user-only stop chord and resume, read/exec permission tiers, the `computer_actions`
tool, and the tips. The old free-form actions `call` (method chains) and `run` (JavaScript with a
`desktop` global and an eval prelude) are **not** restored as-is: the discrete action set plus
`computer_actions` batches covers driving the desktop, and the accessibility reads are added as
discrete actions below. See Open question 4.

### 4.2 Settings (`computer` section of `omo.jsonc`)

Keys and types are already in `config-keys.md` (`computer`) and
`HEAD crates/maho-config/src/schema.rs:605-627`; this section gives their **meaning and
defaults** (read by the new code; the schema needs no change).

| Key | Default | Meaning |
| --- | --- | --- |
| `computer.enabled` | `true` on Linux, macOS, Windows; `false` elsewhere | `false`: no `native` backend, `/computer` answers that computer use is off and how to turn it on |
| `computer.display` | `"all"` | display selection passed to the engine session |
| `computer.max_width` / `max_height` | `3840` / `2400` | screenshot downscale bounds |
| `computer.screenshot_max_bytes` | `5000000` | encoded screenshot cap |
| `computer.stop_hotkey` | `ctrl+alt+cmd+escape` on macOS, `ctrl+alt+shift+escape` elsewhere | user stop chord armed by the engine |
| `computer.allow_host_relay_only_stop` | `false` | allow sessions whose only stop path is the host relay |
| `computer.macos_canary` | `"session"` | macOS permission canary policy, passed through |
| `computer.audit_log.enabled` | `true` | write the engine audit to `<session dir>/.computer-audit.jsonl` (**interface fact** file name) |
| `computer.screenshot_gc.enabled` | `true` | when false nothing is ever stale |
| `computer.screenshot_gc.stale_ms` | `43200000` | screenshot artifacts older than this are removed |
| `computer.screenshot_gc.scan_interval_ms` | `1800000` | GC scan period |
| `computer.engine_path` | unset | explicit engine executable |
| `computer.cua_adapter` | `false` | register `computer_actions` |

Invalid values (schema violations) make the native backend unavailable for the session; `/computer`
says the settings are invalid and names the offending key paths. Settings are read once at
session start through `maho-config` (the same loader other extensions use).

### 4.3 Engine location and lifecycle

- Engine executable, first hit: `computer.engine_path` (must exist); `senpi-desktop-engine`
  (`.exe` on Windows) beside the running `mhc` executable (**interface fact**, packaging name).
  Missing: native backend unavailable; `/computer status` shows "engine not found" with the
  paths tried.
- The engine is used through its MIT CLI and JSON-RPC protocol
  (`crates/desktop/senpi-desktop-engine/src/cli.rs`, method table
  `crates/desktop/senpi-desktop-core/src/methods.rs:87-124`; `senpi-desktop-engine --schema`
  prints the full schema). Recommended transport: one stdio child per mhc session
  (`senpi-desktop-engine --stdio`), started lazily by `/computer on` or the first `native`
  action, closed on session shutdown and on `/computer off`. A daemon (`--serve`) is not
  required.
- Session open: `engine.hello`, then `session.open` with the settings of 4.2 mapped to the
  engine's `DesktopSessionOptions` fields (display, size and byte caps, macOS canary,
  host-relay-only stop, audit path, artifact dir = the OS temp dir, screenshot GC), then
  `stopPath.start` with the configured chord.
- Engine notifications `stopPath.changed` update the session's stop state; `engine.log` lines go
  to diagnostics; `audit` is ignored by mhc (the engine writes the audit file itself).

### 4.4 `/computer` command (**interface fact**: name and the five subcommands)

`/computer on|off|status|stop|resume`, argument completion offers the five words, empty argument
= `status`, unknown argument = a warning with the usage line. Registered whenever the host OS is
Linux, macOS or Windows (also when disabled, so it can explain why).

| Subcommand | Effect | Required reply facts |
| --- | --- | --- |
| `on` | start the engine session (4.3), arm the stop chord, make the `computer` tool's `native` backend usable and the default backend | that it is on, which stop chord stops it, the engine backend name from `capabilities` |
| `off` | close the engine session, disarm | that it is off |
| `status` | no side effects except reading engine state | enabled/disabled; on/off; engine state (not started / running / exited with code); engine path and how it was found; stop path kind (`global`, `host-relay`, `none`) and whether a stop is latched with its reason; on macOS when the engine is not running: which of Screen Recording / Accessibility permissions are missing (from `capabilities` once running, else "unknown until on") |
| `stop` | `stopPath.stop` — latch a stop; all native input is refused until resume | that input is stopped and only the user can resume |
| `resume` | `stopPath.resume` — lift a latched stop | that input is resumed, or "nothing to resume" |

Unavailable cases reply with one warning each and do nothing else: unsupported OS; `computer.enabled`
false (say which key to set and that a new session is needed); invalid settings; engine not found.
In print/RPC mode (no UI) the status text is also written to the diagnostics stream.

**User-only rule (interface behaviour):** `stop` and `resume` exist only as user commands and the
stop chord; the agent's tools can never resume. A latched stop survives `/computer off` and `on`
until the user resumes. Outside mhc, `senpi-desktop-engine --resume` also lifts it (engine CLI).

### 4.5 `computer` tool, `native` backend

Extend the existing tool's `backend` parameter with `native`. Default backend when the caller
omits it: `browser` if a browser tab is open, else `native` when computer use is on, else
`desktop` (current behaviour otherwise unchanged).

Actions on `native` (reuse the existing parameter names of the `computer` tool):
`screenshot`, `click`, `double_click`, `move`, `drag`, `scroll`, `type`, `key`, and new
read actions `windows`, `displays`, `capabilities`, `ax_snapshot`, `ax_query`, `ax_element_at`,
`clipboard_read`, plus `clipboard_write`, `raise_window`, `ax_click`, `ax_set_value`,
`close` (ends the engine session without turning computer use off). Each maps to the engine
method of the same purpose (`capture`, `click`, `moveMouse`, `drag`, `scroll`, `typeText`,
`keyChord`, `windows`, `displays`, `capabilities`, `ax.snapshot`, `ax.query`, `ax.elementAt`,
`clipboard.read`, `clipboard.write`, `raiseWindow`, `ax.click`, `ax.setValue`, `session.close`).
New parameter names (`window`, `ref`, `value`, `query`) are the implementer's; document them in
the tool description.

- Not on yet: the call fails with an error telling the agent to ask the user to run `/computer on`.
- Stop latched: input actions fail with an error saying the user stopped computer input; read
  actions still work.
- Screenshots are returned as image content; pointer coordinates are pixels of the latest
  screenshot of the same target.
- **Permission tiers** (the tip `--permission computer:exec=deny` depends on this): the tool's
  permission parser returns permission `computer` with pattern `read` for `screenshot`, `windows`,
  `displays`, `capabilities`, `status`, `ax_*` reads and `clipboard_read`, and `exec` for every
  other action and for any malformed input. The browser and desktop backends keep their current
  permission behaviour.

### 4.6 `computer_actions` tool (**interface fact** name)

Registered only when `computer.enabled` and `computer.cua_adapter` are true. A batchable,
coordinate-only action tool for models trained on CUA-style actions; it always uses the `native`
backend.

Parameters (**interface facts**: names and enums): `action` (required) one of `screenshot`,
`click`, `double_click`, `move`, `drag`, `scroll`, `type`, `keypress`, `wait`, `batch`; `x`, `y`
(numbers); `button` (`left`|`right`|`middle`, default left); `to_x`, `to_y` (drag end);
`scroll_x`, `scroll_y` (pixels; positive = right / toward the end of content; one wheel notch is
about 40 px on every OS); `text`; `keys` (array of strings, at least one, pressed together);
`ms` (integer ≥ 0); `timeout` (seconds, > 0, per action); `include_screenshot` (boolean, capture
after the action); `actions` (for `batch`: array of action objects with the same fields minus
`batch`). Fields not used by the chosen action are refused before any input with an error whose
code is `COMPUTER_INVALID_ARGUMENTS` (**interface fact** error code). Batch actions run in order
and stop at the first failure, reporting which index failed. Permission tier: `read` for
`screenshot` and `wait` only, `exec` otherwise.

### 4.7 Tips

The five tips in `HEAD crates/maho-interactive/src/tips/catalog/computer_tips.rs:3-50` require the
command `computer`; they become visible automatically once `/computer` is registered. Their texts
must stay true: default chords as in 4.2, `/computer resume`, `/computer status` showing missing
macOS permissions, and `--permission computer:exec=deny` blocking input but not reads.

### 4.8 Where it goes

- `crates/maho-browser`: new module (suggested `native_desktop`) implementing the engine client
  over the MIT engine protocol (depend on `maho-senpi-desktop-core` for types/schema); extend
  `computer` dispatch (`HEAD extension.rs:754-870`) with the `native` backend; add the permission
  parser; register `computer_actions` and `/computer` in `BrowserExtension::register`
  (`HEAD :1014`). Settings come in through `crates/maho-cli/src/cli/browser_automation.rs`
  (which already configures the extension).
- No change to `crates/desktop/*` is required.

### 4.9 Tests

Use the MIT fake backend (`crates/desktop/senpi-desktop-backend-fake`) through an engine built
for tests, or a scripted stdio JSON-RPC fake; never the real desktop in CI.

1. Given `computer.enabled: false`, when `/computer on` runs, then one warning names
   `computer.enabled`, no engine process starts, and `computer` rejects `backend: "native"`.
2. Given a fake engine, when `/computer on`, then the fake receives `engine.hello`,
   `session.open` (with `display` `"all"` and the audit path ending `.computer-audit.jsonl`
   inside the session dir) and `stopPath.start` with the platform default chord, in that order.
3. Given `computer.audit_log.enabled: false`, then `session.open` carries no audit path.
4. Given on, when the agent calls `computer {action:"click", x:1, y:2}`, then the fake gets
   `click` with those coordinates; given the fake reports a latched stop, then the same call
   fails with the user-stopped error and `computer {action:"screenshot"}` still succeeds.
5. Given a latched stop, when the agent calls any tool action, then no `stopPath.resume` is ever
   sent; when the user runs `/computer resume`, then exactly one is sent.
6. Permission parser: `screenshot` → `read`, `click` → `exec`, `{}` → `exec`.
7. Given `cua_adapter: true`, then `computer_actions` is registered; `{action:"click", x:1, y:1,
   text:"a"}` fails with `COMPUTER_INVALID_ARGUMENTS` and the fake receives nothing; a `batch`
   whose second action fails reports index 1 and the third is not sent.
8. Given no engine beside the executable and no `engine_path`, then `/computer status` lists the
   paths tried and says the engine was not found.
9. Given on, when the session shuts down, then the engine child has exited (await its exit).

Real-surface check (manual, on a Linux X11 or macOS desk): in the TUI run `/computer status`
(shows engine path beside `mhc`, stop path), `/computer on`, ask the agent to take a screenshot
and click a visible button, press the stop chord, observe the next input action is refused,
run `/computer resume`. A `Tip:` line for computer use can now appear (`mhc --list-tips` shows
the five `computer.*` ids as eligible).

---

## 5. E8 Browser skill bridge

### 5.1 Behaviour to restore

The shipped browser skill's guard (`HEAD assets/omo-latest/skills/browser/scripts/browser-engine-guard.mjs:12-13, 299-320`)
calls the tool `omo_browser_bridge` from eval cells. Restore it (**interface facts**: tool name
`omo_browser_bridge`, event name `omo.browser.state`, RPC method `omo.browser.stop`).

- Tool exposure **Eval** (callable only from eval cells, not listed to the model), parallel
  execution, no permission prompts (its permission parser returns no requests).
- Parameters: `op` (required) one of `state`, `status`, `stopped`; `data` (object, any keys).
- Session state: a boolean `stopped`, initially false.
- `op: "state"`: `data` must be an object with string `engine` and string `status`; otherwise
  reply `{"ok": false, "stopped": <stopped>, "reason": "invalid_state"}`. When valid, publish an
  extension RPC event named `omo.browser.state` whose data is `data` unchanged, then reply
  `{"ok": true, "stopped": <stopped>}`.
- `op: "status"` (and any other value): reply `{"ok": true, "stopped": <stopped>}`.
- `op: "stopped"`: set `stopped = true`, reply `{"ok": true, "stopped": true}`.
- Reply format: `details` is the JSON object; the text content is the same object serialised.
- RPC `omo.browser.stop` (params ignored): set `stopped = true`, answer `{"stopped": true}`.
- Any user input that does not come from an extension (interactive or RPC source) clears
  `stopped` (the user spoke again, so browser use may continue).
- Event publication uses the same channel other extensions use for app-visible events
  (`senpi:extension-rpc-event` with `{name, data}`, e.g.
  `HEAD crates/builtins/maho-ext-terminal/src/extension.rs:2303`).

### 5.2 Where it goes

`crates/maho-browser` (new module, suggested `skill_bridge`), registered from
`BrowserExtension::register`. Use `register_tool_with_extension_context`
(`HEAD crates/maho-ext-api/src/types.rs:6405`) and `rpc_handle` (`:6334`).

### 5.3 Tests

1. `{op:"state", data:{engine:"builtin", status:"acting"}}` → one `omo.browser.state` event with
   exactly that data, reply ok true, stopped false.
2. `{op:"state", data:{engine:1}}` → reply reason `invalid_state`, no event.
3. RPC `omo.browser.stop` → `{stopped:true}`; then `{op:"status"}` → stopped true.
4. After that, an interactive input event → `{op:"status"}` reports stopped false; an
   extension-sourced input does not clear it.
5. The tool's exposure is Eval and its permission parser yields no requests.

Real-surface check: in an eval cell, `await tool.omo_browser_bridge({op:"status"})` returns
`{ok:true, stopped:false}`; through `mhc --mode rpc`, invoking the extension RPC
`omo.browser.stop` and then running the browser skill's guarded session shows the guard
reporting the user's stop instead of `undefined`.

---

## 6. E9 App-hosted toolkits

### 6.1 Behaviour to restore

A desktop app that hosts mhc sessions can offer toolkits it serves itself (for example an in-app
browser, or a "thread" toolkit). **Interface facts:** tool `omo_desktop_toolkit`, event
`omo.toolkit.request`, RPC `omo.toolkit.grant`, session-context key `omo_toolkits`, tool name
prefix `desktop_`.

- **Offer:** the app sets session context key `omo_toolkits` (in `ExtensionProfile.session_context`,
  `HEAD crates/maho-ext-api/src/types.rs:4146-4158`) to a comma-separated list of toolkit names;
  entries are trimmed, empty entries dropped, duplicates collapsed.
- **Tool `omo_desktop_toolkit`** (exposure Eval, parallel, no permission prompts). Parameters:
  `op` (required, only `acquire`), `toolkit` (required string).
  - Not offered at all (key missing or blank): reply `{"ok":false,"reason":"unavailable"}` for a
    well-formed acquire, `{"ok":false,"reason":"invalid_request"}` otherwise.
  - Offered: malformed → `invalid_request`; toolkit not in the offer → `unavailable`; otherwise
    create a fresh request id, publish event `omo.toolkit.request` with data
    `{"requestId": <id>, "toolkit": <name>}`, and wait for the grant, the tool call's abort
    signal, or a 20 s timeout. Reply `{"ok":true,"grant":{"endpoint":…, "tokenFile":…}}`, or
    `{"ok":false,"reason":"cancelled"|"timeout"|<refusal reason>}`.
- **RPC `omo.toolkit.grant`** params: `requestId`, and either `grant: {endpoint, tokenFile}` or
  `refusal: {reason}`. Unknown/settled request id → answer `{"accepted": false}`. Otherwise
  settle the waiting request and answer `{"accepted": true}`. A grant is valid only when
  `endpoint` is an `http` URL on host `127.0.0.1` with no user info and no (non-empty) query, and
  `tokenFile` is an absolute path; an invalid grant settles the request with reason
  `invalid_grant`. A refusal without a reason settles with `invalid_grant`.
- The token itself is never put in a tool result; only the token file path travels.
- **Thread toolkit discovery** (when `thread` is in the offer): the session acquires `thread`
  once in the background at session start; the first real agent turn (not a prompt-cache
  preview) waits for that attempt to finish. With the grant it connects to `endpoint` as an MCP
  Streamable-HTTP server, sending `Authorization: Bearer <contents of tokenFile, trimmed>`,
  lists tools (following `nextCursor`), and registers each valid tool as `desktop_<name>`
  (valid: name such that `desktop_<name>` matches `^[A-Za-z0-9_-]{1,64}$`, input schema of type
  object; invalid descriptors are skipped with a diagnostic). Calls forward to `tools/call`
  with the session's own grant and map MCP content/isError/structuredContent to the tool result.
  A name already registered by anything else is not overridden. On failure (timeout, refusal,
  listing error) retry in the background before later turns after 2, then 3, then 5 turns, and
  never block a prompt on a retry. Session shutdown aborts any running attempt.
- The engine's own MCP mode also names tools `desktop_*`; those are not registered by mhc, so
  there is no clash in practice; if one exists, the first registration wins.

### 6.2 Where it goes

New module in `crates/maho-browser` (suggested `app_toolkits`) or a small new crate if the
browser crate should stay app-agnostic; registered through `default_extensions.rs` as factory id
`app-toolkits`. The MCP HTTP client: reuse `maho-ext-mcp`'s Streamable-HTTP transport if it can
be driven with a custom header, else a minimal client.

### 6.3 Tests

1. Context without `omo_toolkits`: acquire `browser` → `unavailable`; `{op:"x"}` →
   `invalid_request`.
2. Context `" thread ,,browser , thread"`: acquire `browser` emits one `omo.toolkit.request`;
   answering the RPC with a valid grant returns `{accepted:true}` and the tool replies ok with the
   grant; a second RPC with the same id → `{accepted:false}`.
3. Grants rejected: `https://127.0.0.1:1`, `http://localhost:1`, `http://u:p@127.0.0.1:1`,
   `http://127.0.0.1:1/?t=x`, relative token file → tool reply reason `invalid_grant`.
4. No answer: with a test timeout injected (not the 20 s default), the reply is `timeout`; aborting
   the call yields `cancelled`.
5. `thread` offered and a local fake MCP HTTP server listing `send` and a bad `x y`: after the
   grant, `desktop_send` is registered, `desktop_x y` is not, and calling `desktop_send`
   reaches the fake with the bearer token from the file.
6. Fake refuses the first grant: the next turn does not wait; a retry happens on the following
   turn (count `omo.toolkit.request` events per turn).

Real-surface check: `mhc --mode rpc` with a client that sets session context
`omo_toolkits=browser`, runs an eval cell `await tool.omo_desktop_toolkit({op:"acquire", toolkit:"browser"})`,
observes the `omo.toolkit.request` event on the RPC stream, answers `omo.toolkit.grant`, and sees
the cell resolve with the grant.

---

## 7. E10 git-master commit attribution

### 7.1 Behaviour to restore

When the agent loads the git-master skill, the loaded text is adjusted according to
`git_master.*` (keys already in `config-keys.md` and `HEAD crates/maho-config/src/schema.rs:687-698`).

- **Trigger:** a successful tool result of
  - `read` whose `path` (or `file_path`) ends with `/git-master/SKILL.md` after replacing `\`
    with `/`, or
  - the `skill` tool (`HEAD crates/maho-skills/src/tool.rs:139-196`) for skill `git-master`
    without a relative path (the full skill text).
- **Settings**, resolved per session cwd through `maho-config`:
  - `commit_footer`: `false` (default) = none; `true` = mhc's built-in footer text; a string =
    that text.
  - `include_co_authored_by`: boolean, default per `config-keys.md` (see Open question 6).
  - `git_env_prefix`: default `GIT_MASTER=1`; empty string disables prefixing. Valid only when it
    is a single-space-separated list of `NAME=value` pairs with `NAME` matching
    `[A-Za-z_][A-Za-z0-9_]*` and `value` matching `[A-Za-z0-9_-]*`; an invalid prefix is treated
    as empty (and a diagnostic is logged once).
- **Prefix rewrite** (when the prefix is non-empty and valid): in the first text block of the
  result, after the skill's front matter (or at the start of the skill body when the `skill` tool
  already stripped it, i.e. right after the wrapper's preamble line), insert a section that tells
  the agent every git command must start with the prefix and shows example commands with it;
  and inside every fenced `bash` code block of the skill text, prefix each command line that
  starts with `git ` (after indentation) with `<prefix> `, leaving lines that already start with
  the prefix untouched.
- **Attribution directive** (when a footer is configured or the trailer is enabled): append one
  text block containing an opening marker, the rules and a closing marker. Required facts:
  - the footer text, to be placed in the commit body of every commit, when configured;
  - when the trailer is enabled: every commit carries the configured `Co-authored-by:` trailer,
    supplied through git's own `--trailer` option combined with
    `-c trailer.ifexists=addIfDifferent` (git's built-in de-duplication; both are git CLI
    interface); when disabled: the directive states that no such trailer is added;
  - an example `git commit` command line that combines the prefix, the trailer option and the
    footer as configured.
  The marker is a fixed tag chosen by the implementer (suggested `<commit_attribution>`); if any
  text block of the result already contains it, the directive is not appended again.
- Nothing applies (result unchanged) when the prefix is empty and neither footer nor trailer is
  enabled.
- One info diagnostic per application listing the effective settings.

### 7.2 Where it goes

`crates/maho-skills` (the skill loader owner): a `ToolResult` handler registered in the skills
extension (`HEAD crates/maho-cli/src/cli/skill_library.rs` builds it), suggested module
`commit_attribution`. `maho-git` is the alternative owner; pick one, not both.

### 7.3 Tests

1. `read` of `/x/git-master/SKILL.md` with defaults → first block contains the prefix section
   and `GIT_MASTER=1 git status` inside a bash block where the original had `git status`.
2. `git_env_prefix: ""`, footer false, trailer false → result unchanged.
3. `commit_footer: "Made with mhc"`, trailer true → one appended block containing the marker,
   `Made with mhc`, `--trailer`, `trailer.ifexists=addIfDifferent`, and an example command
   starting with the prefix.
4. Trailer false, footer true → block says not to add a Co-authored-by trailer and includes the
   built-in footer.
5. Input already containing the marker → no second block.
6. `read` of `/x/other/SKILL.md`, or an error result → unchanged.
7. `git_env_prefix: "A=1;rm"` → treated as empty.
8. `skill` tool for `git-master` → same rewrite as test 1, applied after the wrapper preamble.
9. Windows-style path `C:\s\git-master\SKILL.md` → handled.

Real-surface check: with `"git_master": {"commit_footer": true, "include_co_authored_by": true}`
in `~/.omo/omo.jsonc`, ask mhc to commit a change using the git-master skill; `git log -1`
shows the footer in the body and one `Co-authored-by:` trailer, and the bash commands in the
session transcript start with `GIT_MASTER=1`.

---

## 8. E11 Side panel memory and usage readers

### 8.1 Behaviour to restore

`SidePanelExtension::default()` leaves `memory` and `usage` as `None`
(`HEAD crates/maho-side-panel/src/extension.rs:69-76`), so both sections never render. The panel
side is done (`sections.rs:216` usage, `:354` memory; contract in `side-panel.md` §5). Provide the
two readers and pass them in `default_extensions.rs:152`.

**Usage reader** (`UsageReader`, `HEAD crates/maho-side-panel/src/panel.rs:64`):

- Source: `maho_core::subscription_limits::limit_store::subscription_limits().snapshot()`
  (`HEAD crates/maho-core/src/subscription_limits/limit_store.rs:313, 478`), which providers
  already fill from response headers and the usage poller.
- Choose the account(s) relevant to the session: the account serving the session's current model
  provider first; then other accounts with data. Never mix numbers of two accounts in one row.
- Map each `LimitWindow` to `UsageWindow`: `label` = the window label prefixed with a short
  account name when more than one account is shown; `percent` = `used_percent`; `resets_in` =
  human duration until `resets_at` (none when absent or past); `updated_ago` = age of
  `reported_at`; `error` = the account's `error`.
- No accounts → `None` (section hidden). Failures never raise.
- Refresh cadence is the panel's (`usage_poll_seconds`); the reader itself does not poll the
  network.

**Memory reader** (`MemoryStatus`, `HEAD crates/maho-side-panel/src/extension.rs:34`):

- `None` when `memory.enabled` is false or git is unavailable or the memory extension is not
  active (lane child).
- `identity` = `maho_memory::engine::identity_for(view, cwd)` (`HEAD crates/maho-memory/src/engine.rs:129`).
- Rows (each present only when known): store state (not created yet / HEAD short sha and the
  number of uncommitted entries, as in `engine::status_line`, `engine.rs:807-833`); queued fact
  batches (count of pending batch files under the identity's `facts_queue` directory,
  `identity_layout.rs:86`); parked/failed batches (from the facts failures file); pending recall
  items (`recall_pending`, `identity_layout.rs:92`).
- Reading must be cheap (directory listings and one `git` status at most) because the panel
  calls it after turns; the panel's own 5 s throttle applies.

### 8.2 Tests

1. Given a limit store with one account and windows `5h` 41 % and `7d` 3 %, then the reader
   returns two windows with those labels/percents and no account prefix.
2. Two accounts → labels carry account names; no window mixes accounts.
3. Empty store → `None`.
4. Memory disabled in config → `None`; a temp memory root with an initialised repo and two
   pending batch files → identity matches `identity_for` and a row reports 2 queued.
5. With the readers wired and `side_panel.sections.usage: true`, the rendered panel (existing
   panel render test harness) contains a `USAGE` heading; with defaults it contains `MEMORY`.

Real-surface check: in a TUI with `"side_panel": {"enabled": true, "sections": {"usage": true}}`
and a wide terminal, after one turn on a subscription account the panel shows a USAGE section
with percent bars, and a MEMORY section headed by the memory identity.

---

## 9. E12 Thread tools

### 9.1 Decision and staging

Restore the 17 tools by name (**interface facts**, skills and user prompts call them as
`tool.thread_<verb>()` in eval cells): `thread_create`, `thread_list`, `thread_read`,
`thread_send`, `thread_interrupt`, `thread_close`, `thread_handoff`, `thread_rename`,
`thread_set_model`, `thread_set_reasoning`, `thread_archive`, `thread_report`, `thread_outbox`,
`thread_outbox_ack`, `thread_answer`, `thread_bind`, `thread_bindings`.

They are built on the MIT file-store gateway (`crates/maho-gateway`, spec `gateway.md`), not on
the old SQLite/socket design, and are **local to one machine** (no device addressing). Stages,
each independently shippable:

- **A (peer control):** list, read, send, interrupt, close, rename, archive, set_model,
  set_reasoning.
- **B (session lifecycle):** create, handoff.
- **C (chat relay):** bind, bindings, report, outbox, outbox_ack, answer.

All are registered only when the gateway is enabled (`gateway.enabled`, default true), exposure
**Eval** (callable from eval cells; when no eval tool is active they are exposed directly).
`session_list`/`session_send` stay as they are.

### 9.2 Common contract

- **Addressing.** `thread` accepts: a session id; a unique session-id prefix of ≥ 4 chars; an
  alias (exact); a name (case-insensitive, exact; `thread_handoff` with `match: "fuzzy"` also
  accepts a unique case-insensitive substring); `self` = the caller (only where stated). No match →
  error code `not_found`; several → error `ambiguous` with the candidates (thread, name, cwd) and
  nothing is done. Every result that names a session includes `thread` = the session id to pass
  back.
- **Scope.** By default only sessions whose workspace matches the caller's are visible (workspace
  = git top-level of `cwd`, else `cwd`). `all_scope: true` widens to every session on the machine.
- **Status** of a session: `running` (live, a turn in progress), `idle` (live, no turn),
  `inactive` (not live but its session file exists and is known to the store), `archived`
  (archive flag set, any liveness).
- **Idempotency.** Mutating tools accept `idempotency_key`; a repeat with the same key and caller
  within 10 minutes returns the first result without acting again (ledger in the store).
- **Errors** are tool errors with a `details.code` from: `not_found`, `ambiguous`,
  `invalid_arguments`, `not_live`, `self_target`, `turn_mismatch`, `unread_messages`,
  `hop_limit`, `unsupported`, `io`.
- **Limits** (**interface facts**: the bounds that eval-cell callers and skills of the previous build were written against; kept so the same calls are accepted): message ≤ 32 768 bytes; summary ≤ 200 chars; name ≤ 200 chars; alias ≤ 64 chars
  matching `[A-Za-z0-9_.-]+`; `thread_read` `max_bytes` default 131 072, max 1 048 576; any
  `wait_ms` max 600 000.
- **Store extensions** (all under the gateway root, atomic temp-and-rename writes, readers
  ignore dotfiles and unparsable files — same rules as `gateway.md` §2):
  - endpoint record gains optional fields `alias`, `session_file` (absolute path of the
    session JSONL), `turn` (`{id: string, running: bool}` updated at turn start/end), `model`,
    `reasoning`; `version` stays 1, unknown fields are ignored by old readers;
  - `known/<session id>.json`: last endpoint record kept after the session exits (for
    `inactive` sessions and handoff), removed by `thread_close`;
  - `archived/<session id>` marker file;
  - `control/<session id>/<id>.json`: control records (interrupt, close, set_model,
    set_reasoning, rename) consumed by the target session's existing poll loop, oldest first,
    deleted after being applied.

### 9.3 Stage A tools

| Tool | Params (**interface facts**) | Behaviour | Result facts |
| --- | --- | --- | --- |
| `thread_list` | `all_scope?`, `state?` (array of `running`/`idle`/`inactive`/`archived`, ≥ 1), `idempotency_key?` | sessions in scope; archived hidden unless `state` includes `archived`; caller marked | rows: `thread`, `name`, `alias`, `status`, `cwd`, `model`, `started_at`, `self` |
| `thread_read` | `thread`, `cursor?`, `max_bytes?`, `wait_ms?`, `all_scope?`, `idempotency_key?` | reads the target's session file (live or inactive): user/assistant text and tool-call summaries since `cursor` (opaque string; omitted = tail of `max_bytes`); with `wait_ms`, if nothing is new waits until the file grows or the target's turn ends, bounded by `wait_ms` | `thread`, `status`, `text`, `cursor` (pass back), `truncated`, `latest_output` (last assistant message text) |
| `thread_send` | `thread`, `message`, `delivery?` (`auto`/`steer`/`follow_up`, default `auto` = steer when the target is running, follow-up otherwise), `expected_turn_id?`, `summary?`, `collapse_key?` (1–200), `all_scope?`, `idempotency_key?` | writes a gateway delivery (`gateway.md` §6 rules incl. hop limit); `expected_turn_id` given and different from the target's current turn → `turn_mismatch`; `collapse_key`: an undelivered earlier delivery from the same caller with the same key is replaced | `thread`, `delivery_id`, `delivered_as`, `hop` |
| `thread_interrupt` | `thread`, `turn_id?`, `all_scope?`, `idempotency_key?` | control record `interrupt`; target aborts its running turn (only if `turn_id` matches when given) and the background jobs that turn started | `thread`, `interrupted` (bool), `background` (list of stopped job ids/descriptions reported back via a reply file, empty when unknown within 5 s) |
| `thread_close` | `thread?` (omit or `self` = caller), `force?`, `graceful?`, `wait_ms?` (1–600 000), `all_scope?`, `idempotency_key?` | refuses with `unread_messages` (listing delivery ids) when the target inbox has pending deliveries, unless `force`; `graceful` = wait for the running turn to end (bounded by `wait_ms`) before closing; target ends its session process cleanly; with `force`, pending deliveries are deleted | `thread`, `closed` (bool), `reason`, `dropped_deliveries` |
| `thread_rename` | `thread?` (omit/`self` = caller), `name?` (1–200), `alias?` (1–64), at least one of them; `all_scope?`, `idempotency_key?` | updates the endpoint record; the target also renames its session (session name entry) | `thread`, `name`, `alias` |
| `thread_set_model` | `thread`, `model` (≥ 1 char), `provider?`, `all_scope?`, `idempotency_key?` | control record; target resolves the model through its normal model lookup at its next idle point and switches; unknown model → target reports failure | `thread`, `model`, `applied` (bool), `error?` |
| `thread_set_reasoning` | `thread`, `level` (one of the host's thinking levels: `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, as defined by `HEAD crates/maho-ai/src/types.rs:209-219`), `scope?` (`session` default, or `turn` = next turn only), `all_scope?`, `idempotency_key?` | control record | `thread`, `level`, `scope`, `applied` |
| `thread_archive` | `thread`, `archived?` (default true), `all_scope?`, `idempotency_key?` | sets/clears the archive marker | `thread`, `archived` |

Results that depend on the target applying a control record wait for the target's reply file up
to 5 s; if no reply arrives the result says `applied: "pending"` (the record stays queued).
Targets that are `inactive` accept only read, rename, archive; other tools return `not_live`.

### 9.4 Stage B tools

- `thread_create` `{message?, name?, alias?, cwd?, worktree?: {branch, base?}, idempotency_key?}`:
  starts a new long-lived mhc session process in `cwd` (default caller's cwd), detached from the
  caller; with `worktree`, first creates a git worktree on `branch` from `base` (default HEAD)
  using `maho-isolation`'s worktree backend and runs there. When a terminal multiplexer pane can
  be opened (the `maho-team` pane launcher), the session opens there; otherwise it runs headless
  (RPC mode) and is reachable only through gateway tools. `message` is delivered as its first
  prompt. Result: `thread`, `name`, `alias`, `cwd`, `pane` (when any). Not available from print
  mode children (`unsupported`).
- `thread_handoff` `{thread, message, match?: "exact"|"fuzzy", expected_turn_id?, summary?,
  all_scope?, idempotency_key?}`: moves the current request to an existing session that has the
  context. Live target → same as `thread_send` (follow-up). Inactive target → reopen it from its
  session file the way `thread_create` starts a session, then deliver. Result includes `thread`
  and `reopened` (bool); the caller is told to stop working on the request.

### 9.5 Stage C tools (chat relay)

A *binding* ties the calling session to a chat thread of an external connector (a separate
program that posts to Slack, Telegram, etc. and is out of scope). Store:
`bindings/<binding id>.json` (`binding_id`, `session_id`, `platform`, `account_id`, `chat_id`,
`thread_id?`, `created_at`, `expires_at?`) and `outbox/<binding id>.jsonl` (one row per line:
`cursor` integer starting at 1 and increasing by 1, `kind`, `text`, `request_id?`,
`request_kind?`, `reply_token?`, `created_at`, `posted_at?`, `provider_message_id?`).

- `thread_bind` `{platform, account_id, chat_id, thread_id?, ttl_seconds?}` → creates or returns
  the caller's binding for that chat target; result `binding_id`, `expires_at`.
- `thread_bindings` `{}` → the caller's live bindings.
- `thread_report` `{kind: milestone|report|question|completion, text, binding_id?, request_id?,
  request_kind?: question|select|confirm|input|editor, idempotency_key?}` → appends an outbox row
  to the given binding (or the caller's only binding; several → `ambiguous`). `question` rows get
  a fresh `reply_token`. Result `binding_id`, `cursor`, `reply_token?`.
- `thread_outbox` `{binding_id, after_cursor?, limit? (1–500, default 100), idempotency_key?}` →
  rows with cursor > `after_cursor` not yet acknowledged, plus `next_cursor`.
- `thread_outbox_ack` `{binding_id, cursor, provider_message_id? (1–256), idempotency_key?}` →
  marks all rows up to `cursor` as posted.
- `thread_answer` `{binding_id, reply_token, answer, idempotency_key?}` → resolves the
  outstanding `question` row with that token: delivers `answer` to the bound session as a gateway
  delivery whose sender is the connector (label names the platform); a used or unknown token →
  `not_found`.

### 9.6 Where it goes

`crates/maho-gateway`: new modules `threads` (tools), `control` (control records and replies,
applied inside the existing poll loop in `extension.rs:150`), `relay` (stage C). The receiving
side needs host hooks the extension API already exposes for steering, aborting, model and
thinking changes and session naming; if one is missing, that tool returns `unsupported` until it
exists (list such gaps in docs/MIT-PROFILE.md).

### 9.7 Tests (per stage, using two in-process sessions on a temp gateway root)

A1 list shows both sessions with `self` on the caller; archived session hidden unless requested.
A2 read with no cursor returns the tail and a cursor; a second read with that cursor after the
target writes one assistant message returns only that message; `wait_ms` returns as soon as the
target writes (await the write event, no sleeps).
A3 send `auto` to a running target is delivered as steer; `expected_turn_id` mismatch →
`turn_mismatch`, no delivery file.
A4 close with a pending delivery → `unread_messages`; with `force` → closed and
`dropped_deliveries` lists it.
A5 rename `self` updates the endpoint record name; alias `bad alias` → `invalid_arguments`.
A6 set_model on an idle target applies and the target's next turn uses the model.
A7 same `idempotency_key` twice → one delivery file.
B1 create with `message` starts a headless session that appears in `thread_list` and has the
message as its first user entry. B2 handoff to an inactive session reopens it.
C1 bind → report question → outbox returns it with a token → answer delivers to the session →
second answer with the same token → `not_found`; outbox_ack hides acknowledged rows.

Real-surface check: open two TUI sessions; in one run an eval cell
`await tool.thread_list()` then `await tool.thread_send({thread: "<other>", message: "hi"})`;
the other session shows the relayed message; `await tool.thread_read({thread: "<other>"})`
returns its reply.

---

## 10. E13 Gateway rules injection

### 10.1 Behaviour to restore

An external gateway program can store per-session operating rules in SQLite; mhc injects them into
the system prompt when configured.

- **Activation:** the merged `gateway` config section has a non-empty array `gateway.scopes`
  (**interface fact** key; `gateway` is already accepted, `HEAD schema.rs:730`, as a free map).
  Otherwise nothing happens.
- **Database** (**interface facts**, written by the external program): `<agent dir>/gateway/gateway.sqlite`,
  table `gateway_rules_blocks` with columns `session_durable_id` (text, primary key — the mhc
  session id), `scope` (text), `version` (text), `block` (text, the rules block ready for the
  prompt), `updated_at` (integer). mhc opens the file **read-only** and never creates it;
  missing file → feature inert for the process.
- **Injection:** before each agent start (`BeforeAgentStart`), look up the row for the current
  session id. Found → return a system prompt that contains the block exactly once, wrapped in a
  begin marker line and an end marker line chosen by the implementer (neutral, e.g. HTML-comment
  markers naming mhc gateway rules). If the incoming system prompt already contains a marked
  region (from a previous turn), replace that region instead of appending another; otherwise
  append the marked block after the prompt separated by a blank line. Not found → no change.
- Rows are not filtered by `scope` in the lookup (the session id is the key); `scopes` only turns
  the feature on. (See Open question 8.)
- Errors (unreadable DB, missing table, locked): no change to the prompt; one diagnostic per
  process.
- Coexistence: the file-store gateway (`gateway.md`) uses the same `<agent dir>/gateway` root;
  it must ignore `gateway.sqlite` and its `-wal`/`-shm` files. When `$MAHO_GATEWAY_DIR` is set,
  the rules database is still looked up under `<agent dir>/gateway/` (it belongs to the external
  program, not to the file store).

### 10.2 Where it goes

`crates/maho-gateway`, new module `rules`, handler registered in `GatewayExtension::register`
(`HEAD crates/maho-gateway/src/extension.rs:150`). SQLite access through the `rusqlite`
dependency already used in the workspace (maho-server storage).

### 10.3 Tests

1. No `scopes` → handler returns no change even when the DB has a row.
2. `scopes: ["team"]`, row for session `S` with block `RULES` → prompt ends with the marked
   `RULES`; feeding that output back in with a changed row `RULES2` yields exactly one marked
   region containing `RULES2`.
3. Row for another session → no change.
4. DB file missing → no change, the file is not created.
5. DB without the table → no change and exactly one diagnostic across two turns.

Real-surface check: create `~/.omo/agent/gateway/gateway.sqlite` with the table and a row for the
id shown by `/session`, set `"gateway": {"scopes": ["x"]}`, start a turn, and confirm via the
exported session (`/export`) or an RPC `get_state` system prompt that the block appears once.

---

## 11. E14 LSP-over-MCP mode and the `lsp-daemon` alias

### 11.1 Behaviour to restore

- `mhc-lsp mcp`: a stdio MCP server (JSON-RPC 2.0, one message per line) exposing the six LSP
  tools with the same names and input schemas as the in-process tools (`maho-lsp`
  `tool_definitions`). It uses the shared language-server daemon when available (same
  `DaemonMode` choice as `LspExtension::from_env`), else runs servers in-process. User config
  comes from the same `ConfigPaths::standard` as the extension (agent dir from the same
  `*_CODING_AGENT_DIR` variables), with the process cwd as the project root. The MCP client
  gives no trust decision, so the project counts as untrusted (`lsp.md` D5): project config
  applies only as `disabled` and its `node_modules/.bin` is not searched. Responds to
  `initialize` (server name `mhc-lsp`, version = crate version, tools capability),
  `notifications/initialized`, `tools/list`, `tools/call` (result content = the tool's text
  output, `isError` on tool errors), `ping`; unknown methods get JSON-RPC error -32601. EOF on
  stdin → exit 0.
- `mhc-lsp` usage text and `--help` list `mcp`.
- **Alias** `lsp-daemon` (**interface fact** binary name, staged as a byte copy of `mhc-lsp` by
  `HEAD tools/package-native.mjs:125-128, 643-646`): when the executable's file stem is
  `lsp-daemon`, no argument means `mcp` (the old default), `mcp` means `mcp`, and `daemon`
  means `serve` with the default socket. Under the name `mhc-lsp`, no argument keeps printing
  usage with exit 2.
- On non-Unix hosts `mcp` works too (in-process servers); only `serve`/`ping`/`socket` keep their
  unix-only message.

### 11.2 Where it goes

`crates/maho-lsp/src/bin/mhc-lsp.rs` (argument dispatch, `HEAD :12-49`) and a new library module
`mcp` in `maho-lsp`. The stdio MCP loop of `crates/maho-ast-grep/src/server.rs` is a pattern to
follow (do not share code across crates unless it already is a library).

### 11.3 Tests

1. Spawn `mhc-lsp mcp`, send `initialize` then `tools/list` → six tools with the expected names.
2. `tools/call lsp_diagnostics` on a file with no configured server → a result with `isError`
   true and a message naming the missing server (no crash).
3. Unknown method → error -32601. Closing stdin → exit status 0 (await the exit).
4. A copy of the binary named `lsp-daemon` started with no arguments answers `initialize`;
   `mhc-lsp` with no arguments exits 2.

Real-surface check: `printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' | <install dir>/lsp-daemon`
prints two responses, the second listing `lsp_diagnostics` and the other five tools.

---

## 12. E15 Python bytecode redirect for shell children

### 12.1 Behaviour to restore

Bundled skills run Python scripts from the installed package. Python must not write
`__pycache__` into the install directory (signed app bundles, `mhc update` package integrity).

- At startup, when neither `PYTHONDONTWRITEBYTECODE` nor `PYTHONPYCACHEPREFIX` is present in the
  environment (present = set, even to an empty string), set `PYTHONPYCACHEPREFIX` in mhc's process
  environment to `<user cache dir>/mhc/pycache`, where the user cache dir is `%LOCALAPPDATA%`
  on Windows (fallback `%APPDATA%`), `$XDG_CACHE_HOME` when set and absolute, else
  `~/.cache` on Linux and `~/Library/Caches` on macOS. The directory is not created eagerly
  (Python creates it).
- Every child that inherits mhc's environment (bash tool, `!cmd`, eval kernels, MCP servers,
  delegated tasks) then gets it; a value the user set is never overwritten.

### 12.2 Where it goes

`maho_cli::cli::setup::startup_process_env` (`HEAD crates/maho-cli/src/cli/setup.rs:16-29`),
which already builds the process environment applied by `maho_process_env::apply`
(`HEAD crates/maho-cli/src/main.rs:173-176`).

### 12.3 Tests

1. Env without both variables and `XDG_CACHE_HOME=/c` (Linux) → result has
   `PYTHONPYCACHEPREFIX=/c/mhc/pycache`.
2. `PYTHONPYCACHEPREFIX=""` present → unchanged (still empty).
3. `PYTHONDONTWRITEBYTECODE=1` → `PYTHONPYCACHEPREFIX` not added.
4. Windows-only test: `LOCALAPPDATA=C:\L` → `C:\L\mhc\pycache`.

Real-surface check: `mhc -p 'run: python3 -c "import os;print(os.environ.get(\"PYTHONPYCACHEPREFIX\"))"'`
prints the cache path; after a bundled skill's Python script runs, `find <install dir> -name __pycache__`
finds nothing.

---

## 13. D13 `process.exit` guard in JavaScript cells

### 13.1 Behaviour to restore

Calling `process.exit(code)` (any code, or none) inside a JavaScript eval cell must not end the
kernel. Instead the cell fails with an error whose `name` is `ProcessExitInCell` (**interface
fact**: scripts and skills may test for it) and whose message says that `process.exit(<code>)`
ran inside a cell (code shown as given, `0` when omitted) and that the kernel and its globals
were kept. The kernel stays up, globals defined earlier survive, and the next cell runs normally
without a `kernelState: "restarted"` marker.

- This applies to code run in the cell and to modules it imports (the override is global inside
  the kernel's JS realm). Kernel infrastructure that must really exit (host channel closed,
  `process-entry.js` paths that call a saved `exit`) keeps using its own saved reference and is
  unaffected (`HEAD crates/maho-codemode/assets/kernels/js/process-entry.js:29, 309-310`).
- `process.exitCode` assignment is not intercepted.
- Child processes spawned from a cell are unaffected.
- Do not restore the old companion tool (`js_kernel_guard`) or its fleet-SDK hint: the guard is a
  kernel property, not a tool, and the hint concerned an OmO-only SDK.

### 13.2 Where it goes

`crates/maho-codemode/assets/kernels/js/` — install the override where the worker realm is
prepared (the `interpose-process.js` / `worker-runtime.js` layer), for both the process kernel and
the inline worker kernel. The existing test that asserts a restart on `process.exit(9)`
(`HEAD crates/maho-codemode/tests/process_isolation.rs:200-209`) changes to assert the new
behaviour; keep a separate test that a real crash (e.g. a native abort) still restarts the kernel.

### 13.3 Tests

1. Cell `globalThis.m = 41`; cell `process.exit(9)` → `ok: false`, `error.name ==
   "ProcessExitInCell"`, message contains `process.exit(9)`; cell `m + 1` → `42`, no
   `kernelState` field.
2. `process.exit()` → message contains `process.exit(0)`.
3. A module imported by the cell that calls `process.exit(1)` at top level → same error in that
   cell; kernel survives.
4. Closing the host channel still ends the kernel process (await its exit).

Real-surface check: in mhc, an eval cell `globalThis.keep = 1; process.exit(3)` shows the
`ProcessExitInCell` error, and the next cell `keep` prints `1`.

---

## Leak self-check (README checklist)

- [x] No fenced code block contains Rust, TypeScript or JS from the SUL tree; the only commands
  are shell lines for real-surface checks.
- [x] No sentence translates or paraphrases a SUL comment, doc comment or prompt. Prompt/message
  texts (comment-checker lead-in, `/computer` replies, git-master sections and directive, thread
  results, rules markers, `ProcessExitInCell` message) are given as required facts only; wording
  is left to the implementer.
- [x] Lists mirroring SUL tables appear only where marked as interface facts: tool names and their
  parameter names/enums (`thread_*`, `computer_actions`, `omo_browser_bridge`,
  `omo_desktop_toolkit`), event/RPC/context-key names, flag names, `/computer` subcommands,
  config keys and default values users rely on, file and table names on disk, third-party release
  versions/asset naming. The ast-grep checksums are deliberately not copied; the implementer
  derives them from the official release. Thread tool limits are restated as contract numbers;
  descriptions, prompt guidelines and SQL text are not reproduced.
- [x] Proposed new identifiers are neutral (`provision`, `native_desktop`, `skill_bridge`,
  `app_toolkits`, `commit_attribution`, `threads`, `control`, `relay`, `rules`, `mcp`, factory ids
  `comment-checker`, `app-toolkits`). OmO-original names appear only as preserved external
  interface names, per the owner's decision for this file.
- [x] OmO-original features are present only because the owner required them (thread tools,
  app toolkits, browser bridge, git-master attribution); the OmO brand footer, the OmO persona
  co-author identity and the OmO fleet-SDK hint are not carried over.

## Open questions

1. **Comment-checker off switch.** The old build had a per-component disable flag; HEAD has
   none. Recommendation: add `comment_checker.enabled` (boolean, default `true`) to
   `config-keys.md` and the schema. Alternative: an extension flag. Decide before E1 lands.
2. **Comment-checker download consent.** E1 downloads a third-party binary on first edit. Keep
   (old behaviour) or download only after `/comment-checker install`? Recommendation: keep the
   automatic download (offline mode and the off switch cover opt-out).
3. **LSP switches in config.** Restore only the two flags (old interface) or also config keys
   (e.g. `lsp.tools_enabled`, `lsp.post_edit_diagnostics`)? Recommendation: flags now, keys later
   if asked.
4. **Computer use `call`/`run` actions and the eval `desktop` prelude.** Section 4 replaces them
   with discrete actions. If scripted multi-step desktop automation in JS cells is wanted, it
   needs its own spec (MIT engine methods are sufficient as a base).
5. **`computer.enabled` default.** Old default was on for supported hosts (input still requires
   `/computer on`). Keep, or default off now that the Python `desktop` backend also exists?
   Recommendation: keep on.
6. **git-master defaults.** `config-keys.md` says `include_co_authored_by` defaults to `false`;
   the old runtime defaulted it to on. The built-in footer text and the co-author identity were
   OmO-branded. Needed: mhc's built-in footer sentence (e.g. naming mhc with its repository URL),
   the trailer identity (name and noreply e-mail), and which default wins. Recommendation:
   default `false` (as documented), neutral mhc footer, trailer identity configurable via a new
   `git_master.co_author` string.
7. **Thread tools across devices and `thread_create` placement.** The spec is local-only and opens
   new sessions in a multiplexer pane or headless. Is cross-device addressing (the old
   account/device model) wanted? Is headless the right fallback, or should `thread_create` refuse
   without a multiplexer?
8. **Gateway rules scope filter.** The rows carry a `scope` column and the config a `scopes`
   list, but lookup is by session id only. Should rows whose `scope` is not in `gateway.scopes`
   be ignored? Recommendation: yes (cheap, safer), if the external writer's semantics allow it.
9. **`lsp-daemon daemon` mapping.** Mapping the old `daemon` word to `mhc-lsp serve` assumes no
   client depends on the old socket protocol; confirm nobody runs `lsp-daemon daemon` directly.

## Leak review (2026-12-10)

Reviewer: clean-room spec reviewer (separate session from the writer). Compared against
`crates/omo/components/maho-omo-{comment-checker,ast-grep,lsp,computer-use,browser-bridge,desktop-toolkit,git-master,side-panel,gateway}/**`,
`crates/omo/{ast-grep-mcp,lsp-daemon,git-bash-mcp}/**` and the old maho-cli startup code in the
pre-removal tree. Owner exception applied: tool, parameter, event, RPC, flag, context-key, config
and on-disk names are interface facts; third-party release versions and asset names are public
facts.

| Checklist item | Result |
| --- | --- |
| No fenced code block from the SUL tree | pass (no fenced code; real-surface checks are shell lines) |
| No translation/paraphrase of SUL comments, doc comments or prompts | **fixed**: §7.1's trailer facts restated the old git-master directive sentence ("exactly once ... pass it with --trailer, never inside -m; trailer.ifexists=addIfDifferent deduplicates ...; after squash ... remove duplicates"); reduced to the required facts (trailer present or absent, carried by git's own `--trailer` and `trailer.ifexists=addIfDifferent`). Other message texts are already specified by facts only. |
| No SUL constant table mirrored row-for-row unless marked | **fixed / marked**: the §9.2 thread-tool limits (32 768-byte message, 131 072 / 1 048 576 read bytes, 600 000 ms waits, name/alias/summary lengths) equal the old field constants; kept for caller compatibility and now explicitly marked as interface facts. The §6 acquire timeout (15 s) and background retry gaps (1, 2, 4 turns) equalled old internal constants; changed to 20 s and 2, 3, 5 turns. The ast-grep triple table and the comment-checker asset naming are public third-party release facts; the ast-grep checksums are not copied. |
| No SUL test vectors reused as test values | **fixed**: §6.3 test 2 used the context string `" browser, , desktop,browser "`, which is verbatim the old toolkit unit-test vector; replaced with `" thread ,,browser , thread"`. Other literals were grepped against the old tests; remaining overlaps are interface names. |
| No proposed identifier is an OmO-internal name | pass (`provision`, `native_desktop`, `skill_bridge`, `app_toolkits`, `commit_attribution`, `threads`, `control`, `relay`, `rules`, `mcp`; `js_kernel_guard` and `post_edit_diagnostics` appear only as an old tool explicitly not restored and an existing MIT HEAD field) |
| OmO-original features | present by owner exception only (thread tools, app toolkits, browser bridge, git-master attribution) |

Changes made: §6.1 timeout and retry gaps, §6.3 tests 2 and 4, §7.1 trailer facts, §9.2 limits
marked as interface facts.
