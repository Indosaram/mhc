# Session role policy and owner-memory requests — clean-room spec

Restores two host features that the current tree still advertises but no longer implements:

- the **session role policy** a supervisor attaches to `open_session` (`context.memory_write`,
  `context.effect_tools`, `context.tools_exclude`); and
- the **owner-memory requests** (`memory_receipts`, `memory_forget`, `memory_correct`) sent as
  session-routed `extension_request`s.

Both are security or trust boundaries. Today a supervisor that asks for a recall-only worker gets
a session with every tool and full memory write access, and the open reports no error.

| Defect id | Summary | Section |
| --- | --- | --- |
| B6 | Host session policy (`memory_write`/`effect_tools` deny, `tools_exclude`) advertised but not enforced | §1-§8 |
| C10 (= B6) | `memory_write = "deny"` not enforced (memory side of B6) | §4, §5 (memory-owned parts), §8 tests M1-M8 |
| C9 | Owner-memory RPC (`memory_receipts` / `memory_forget` / `memory_correct`) advertised with no handler | §9-§12 |

Owner decision recorded for this spec: OmO-original features are in scope, and externally visible
names (RPC capability strings, context keys and values, error codes, custom entry types and fields,
request names, on-disk file names) stay verbatim. Internal identifiers get neutral names (proposals
are given in each section).

---

## 0. Current state (HEAD of the MIT tree)

What exists and can be reused:

| Piece | Where (HEAD) | State |
| --- | --- | --- |
| Context key constants, value check, `tools_exclude` parser (comma list, trimmed, deduplicated, max 128 names, each `^[A-Za-z0-9_.-]{1,64}$`) | `crates/maho-rpc/src/rpc_input_validation.rs:19-30`, `:295-367` | works; called by `session_context_error` at the router |
| Capability strings | `crates/maho-rpc/src/custom_capability.rs:74-108`; advertised in `multi_session_host.rs:909-916`; asserted in `multi_session_host.rs:5259-5269` | advertised, unenforced |
| `invalid_session_context` error code | `crates/maho-rpc/src/rpc_types.rs:55` | works |
| Session context reaches the mount | `crates/maho-cli/src/cli/host_runtime.rs:1382-1387` (`session_profile.session_context`) | works |
| Tool exclusion at registration, with `name*` prefix entries | `crates/maho-core/src/agent_session.rs:16627-16637`; withheld names readable via `withheld_excluded_tool_names()` `:16681` | works |
| `exclude_tools` passed into session construction | `host_runtime.rs:789`, `:895` | passes only what the caller gave; policy adds nothing |
| Extension command gate | `agent_session.rs:710-712` (type), `:14899-14904` (checked before an extension `/name` command runs), setter `:16700` | hook exists, nobody installs it |
| Refusal of client-submitted user bash | `agent_session.rs:14201-14203` (`bash_excluded: ...`), setter `:16710` | hook exists, nobody sets it |
| Carry gate and bash refusal into replacement sessions | `crates/maho-core/src/agent_session_runtime.rs:1228-1263` | works once set |
| Record a custom entry in every replacement session | `agent_session_runtime.rs:704` (`record_on_replacement`) | hook exists, unused |
| Switch-target guard | `agent_session_runtime.rs:347`, `:710` (`set_switch_guard`) | hook exists, unused |
| Extension reload keeps the mount's profile | `crates/maho-cli/src/cli/default_extensions.rs:407-416` (`reloading_runtime_factory(.., profile)`), installed `host_runtime.rs:950` | works; gets whatever profile the mount passes |
| Tool-call blocking from an extension | `maho-ext-api` `ToolCallEventResult { block, reason, terminate }` (`crates/maho-ext-api/src/types.rs:3088`) | works |
| Filesystem policy from an extension | `ExtensionApi::register_filesystem_policy` (`types.rs:7063`), `maho-tools/src/filesystem_policy.rs:18` | works; memory registers none |
| Typed answer for an owner-memory request with no handler | `crates/maho-rpc/src/connection_handler.rs:1738-1742` (`memory_unavailable`) | works |
| Extension RPC handler registration | `ExtensionApi::rpc_handle` (`types.rs:6334`) | works; memory registers none |
| Memory binding entry | `crates/maho-memory/src/engine.rs:26-28` (`memory-binding`, legacy `senpi-memory.session-binding`), written lazily on the first real turn `engine_session.rs:273-311` | has no denial marker |

What is missing:

- `host_runtime.rs:800-802` still claims that the policy is enforced. No code follows that comment.
  `:981-982` is a leftover comment for an unknown-name check that no longer exists.
- `crates/maho-memory/src` never reads `session_context`, so its write tools, its commands and its
  background lanes run in a denied session.
- No module records or reads the policy entry.

---

## 1. Inputs and validation (unchanged, documented for completeness)

Keys in `open_session.context` (all values are strings; interface facts):

| Key | Accepted value | Meaning |
| --- | --- | --- |
| `memory_write` | exactly `deny` | recall-only session: memory can be read but not written, and the session gets no effect tools |
| `effect_tools` | exactly `deny` | the session may write memory but gets no execution, effect or spawning tool |
| `tools_exclude` | comma-separated tool names | these tools are never registered for this session |
| `supervisor_tools` | exactly `work` | out of scope here (already enforced, `host_runtime.rs:985-1006`) |

Any other value of these keys is rejected before the mount by the existing validator. The error is
`invalid_session_context: context memory_write must be "deny", got "<v>".` (or the equivalent for
the other keys and for a bad `tools_exclude`). These checks are not changed.

A key that is absent is not the same as "allow". There is no `allow` value. A session becomes less
restricted only when a new session is opened without the keys (see §3).

---

## 2. Effective policy at open (host, `maho-cli`)

**Where:** a new module `crates/maho-cli/src/cli/session_role_policy.rs` (proposed name; do not
reuse the deleted file's name). It is called from `mount_agent_session_runtime` in
`host_runtime.rs`, directly after the request is destructured (`:780-799`) and before
`create_agent_session_from_services` (`:884`). Replace the stale comment at `:800-802`.

### 2.1 Resolution

Inputs:

- the requested context map;
- every entry already in the session file. The host reads this through
  `SessionManager::entries()` when the open resumes an existing `session_path`; a new session has
  no entries.

Only two kinds of recorded entry count:

1. **Policy entry:** `{"type":"custom","customType":"maho.session-policy","data":{...}}`
   (interface fact: older session files already contain it). The data fields are:
   - `memoryWrite`: `"deny"` or `"allow"`;
   - `toolsExclude`: an array of tool-name strings;
   - `effectTools`: `"deny"`, and present only when that policy is denied.
2. **Memory binding entry:** `customType` `memory-binding`, or the legacy
   `senpi-memory.session-binding`, whose `data.memoryWrite == "deny"`.

The effective policy is the union of the request and the recorded entries:

- `memory_write_denied` is true if the request asks for it, if any policy entry records
  `memoryWrite: "deny"`, or if any binding entry records the denial;
- `effect_tools_denied` is true if the request asks for it, or if any policy entry records
  `effectTools: "deny"`;
- `tools_exclude` is the requested names plus every recorded name. A recorded name is kept only if
  it parses as exactly one valid tool name, so malformed recorded data is ignored and cannot widen
  the set to anything odd.

A later entry never removes an earlier restriction. An entry that says `memoryWrite: "allow"` and
appears after a `deny` entry does not lift the denial. Message text in the transcript, such as a
user message that contains JSON shaped like a policy entry, is never read.

### 2.2 The effective context that extensions see

The profile handed to `create_agent_session_from_services` and to `reloading_runtime_factory`
(`host_runtime.rs:950`) uses the effective policy, not the raw request:

- it carries `memory_write=deny` if that policy is denied;
- it carries `effect_tools=deny` if that policy is denied;
- it carries `tools_exclude=<sorted names joined by ,>` if the set is not empty.

Because of this, a resumed session whose open did not repeat the keys still looks denied to every
extension, including after `/reload`.

### 2.3 Tool exclusion list

The list passed as `exclude_tools` is the caller's own list (CLI `--exclude-tools`) plus:

- every name in the effective `tools_exclude`;
- if memory writes are denied, the **memory write tools** (§4.1) plus the **effect set** (§2.4);
- if effect tools are denied, the **effect set** only. In this case the memory write tools stay.

Entries ending in `*` are prefix patterns. The core already supports them
(`agent_session.rs:16631`).

### 2.4 The effect set (interface fact; it is what `memory_write_deny_effects` and `effect_tools_deny` promise)

Exact names: `bash`, `bash_input`, `bash_output`, `bash_resize`, `kill_bash`, `monitor`,
`powershell`, `eval`, `apply_patch`, `lsp_rename`, `lsp_format`, `ast_grep_replace`,
`generate_image`, `computer`, `task`, `dag`, `workflow`, `workpool`.

Prefix patterns: `task_*`, `team_*`.

These are tool families that can change the machine or other sessions without going through the
`write`/`edit` filesystem policy: shells and process control, code execution, the plain patch
writer, workspace-wide edit tools, image output to any path, desktop control, and child-session
spawners. A child session builds its own unrestricted tools.

**Recommended additions.** The old build did not have these tools. They are effects in today's
tree, so add them to the set and say so in the two capability docs at
`custom_capability.rs:78-97`:

- `browser`: drives pages and can submit forms or download files;
- `git_bash`: the Windows Git Bash runner;
- `session_send`: messages another live session;
- `team`: the bare team tool, which the `team_*` prefix does not match;
- `schedule_prompt` and `schedule_wakeup`: they schedule future turns.

See Open question 1.

`read`, `write`, `edit`, `grep`, `find`, `ls`, `lsp_diagnostics`, `ast_grep` (search), `webfetch`,
`web_search`, `x_search`, `skill`, the supervisor work tools and the memory read tools are **not**
in the set. `write`/`edit` stay registered unless the client lists them in `tools_exclude`. In a
memory-write-denied session the filesystem guard of §4.3 still applies to them.

### 2.5 Checks after the extensions are bound (open fails closed)

These checks go right after `bind_extensions` (`host_runtime.rs:971-980`), where the leftover
comment at `:981-982` is now. Every check that fails calls `session.dispose()` and returns an error
whose text begins with `invalid_session_context: `. No policy entry is recorded when the open fails.

1. **Unknown exclusions.** Some names were requested by this open and are not already recorded.
   For each such name that does not start with `mcp_` and that `withheld_excluded_tool_names()`
   does not contain, the open fails with
   `invalid_session_context: tools_exclude names no registered tool: <comma list>`. `mcp_*` names
   are exempt because MCP tools register after the open, when their server connects.
2. **A memory binding is required.** If memory writes are denied, the open must have produced a new
   binding entry that carries `memoryWrite: "deny"` (§4.2). If effect tools are denied, the open
   must have produced at least one new binding entry. "New" means that the number of binding
   entries grew compared with the count taken before the open. Without it the error says that the
   requested policy needs a memory binding and that none was recorded. It names the likely causes:
   memory disabled, memory engine off, or an identity conflict.
3. The existing `supervisor_tools=work` check stays as it is.

### 2.6 Recording

After the checks pass, the host appends one `maho.session-policy` custom entry, but only if the
effective policy differs from what was already recorded (any of the three parts changed). The data
is:

- `memoryWrite`: `"deny"` or `"allow"`;
- `toolsExclude`: the sorted names;
- `effectTools`: `"deny"`, only when that policy is denied. Omit the key otherwise.

Reopening with the same or a narrower request appends nothing.

### 2.7 Command gate and user bash

If memory writes are denied or effect tools are denied, the host does both of the following before
`bind_extensions`, so that a slash command arriving at session start is already gated:

- it installs the extension command gate (`set_extension_command_gate`) defined in §5;
- it calls `set_user_bash_denied(true)`. Client `bash` RPC commands then fail with the existing
  `bash_excluded: ...` message (`agent_session.rs:14202`).

A plain `tools_exclude` does neither. It hides tools from the model only. This matches the existing
test note at `crates/maho-core/src/agent_session_tests.rs:3233`.

---

## 3. Stickiness across the session's lifetime

| Event | Required behaviour | Mechanism (HEAD) |
| --- | --- | --- |
| Reopen or resume of the same `session_path` with no context | same restrictions as before | §2.1 union with recorded entries |
| Reopen with a narrower context | restrictions are not lifted | §2.1 |
| Reopen with a wider context | restrictions are added and a new entry is recorded | §2.6 |
| `/reload` | extensions see the effective context | §2.2 profile given to `reloading_runtime_factory` |
| `new_session`, `fork` | the replacement session records the same policy entry, keeps the exclusions, the command gate and the user-bash refusal | `record_on_replacement("maho.session-policy", data)` (`agent_session_runtime.rs:704`), called only when the policy restricts anything; the gate and bash refusal are already carried (`:1228-1263`) |
| `switch_session` into another file | refused with a typed error when the target has a different role | `set_switch_guard` (`agent_session_runtime.rs:710`) |

Rules for the switch guard. The host installs it when the policy restricts anything. It evaluates
the target file's recorded entries with §2.1, using an empty request.

- **Memory-write role mismatch.** The target's `memory_write_denied` differs from the current one.
  The switch fails with an error that begins with `invalid_session_context: switch_session ` and
  states, in your own words, the role of this session and the role of the target
  (`memory_write=deny` or unrestricted) and that the target must be opened as a separate session.
- **Effect-tool mismatch.** The switch fails the same way; the two roles named are
  `effect_tools=deny` and its absence.
- **Memory identity mismatch.** The current session is restricted and bound to identity A, and the
  target's newest binding names identity B. The switch fails with an error that begins with
  `invalid_session_context: switch_session ` and names both identities.
  A target with no binding is allowed, and it binds to A.
- An unrestricted session that switches into an unrestricted target is not checked.

---

## 4. Memory-side enforcement (`maho-memory`, C10)

**Where:** a new module `crates/maho-memory/src/write_guard.rs` (proposed). It is wired from
`MemoryExtension::register` (`crates/maho-memory/src/extension.rs:638-830`). It reads
`api.profile.session_context` (the effective context from §2.2). Proposed helper names:
`denies_memory_writes(profile)` and `denies_effect_tools(profile)`. Both return true only for the
exact value `deny`.

### 4.1 Memory write tools (interface fact for this build)

The names are `retain`, `memory_forget`, `memory_apply_patch`, plus the legacy name `memory` in
case any extension still registers it. When memory writes are denied, `register` does not register
`retain`, `memory_forget` or `memory_apply_patch`. The host's exclusion list (§2.3) also lists
them, so they stay excluded even if registration order changes. `recall`, `memory_get` and
`memory_search` stay. First-turn auto-recall and memory projection into the prompt keep working.

### 4.2 Binding at open with the denial marker

When memory writes or effect tools are denied, the memory extension binds the session **at the
session-start event**. Today it binds lazily on the first real turn (`engine_session.rs:273-311`).
It writes the `memory-binding` entry immediately. When memory writes are denied, the binding data
also carries `"memoryWrite": "deny"`, next to the existing `identity`, `repoPathHash` and
`boundAt` fields from `engine.rs:248`. Every later binding entry of a denied session also carries
the marker.

A session is treated as memory-write-denied if the profile denies it **or** any binding entry in
the session records the denial. The second condition covers a host that forgot to pass the context.

If the engine is off (`Engine::is_on() == false`) or memory is disabled (`memory_enabled`,
`extension.rs:322`), no binding is written, and the host check §2.5.2 then refuses the open.

### 4.3 Filesystem guard for `write`/`edit`

When memory writes are denied, the extension registers a `FilesystemPolicy`
(`register_filesystem_policy`). The policy refuses every write-class request whose resolved path is
inside either of these:

- the memory root, that is `MAHO_MEMORY_HOME` or `~/.omo/memory` (`identity_layout.rs:11`, `:56`);
- the mnemopi data directory (`MemoryExtension.data_dir`).

Read requests are allowed. Symlink escapes are resolved before the comparison; reuse
`paths.rs:200-225`. The refusal reason begins with `memory_write_denied: `.

### 4.4 Tool-call guard (defence in depth)

This guard also covers tools that a third-party extension registers under an excluded name, MCP
tools that arrive late, and a host that forgot an exclusion. Register an `EventKind::ToolCall`
handler. It returns `ToolCallEventResult { block: Some(true), reason: Some(<reason>), terminate: None }`
when a call is refused.

**Memory writes denied.** A call is refused with reason prefix `memory_write_denied: ` if any of
the following is true:

- the tool name is a memory write tool. Names are compared case-insensitively, with `-` treated as
  `_`;
- the tool name is in the effect set or matches a prefix pattern;
- the tool name starts with `mcp_` and is not on the read-only MCP allowlist (below);
- the tool is a shell (`bash` or a name ending in `_bash`) and its `command` argument contains the
  bound identity's root path as a substring. This only matters when a shell was not excluded.

**Effect tools denied.** A call is refused with reason prefix `effect_tools_denied: ` if the tool
name is in the effect set or matches a prefix pattern, or if it is an `mcp_*` tool that is not on
the read-only MCP allowlist. Memory write tools are allowed.

**Read-only MCP allowlist** (interface fact). These are the two remote builtin servers of
`crates/maho-mcp-builtins`:

- `context7`: tools `resolve-library-id` and `query-docs`;
- `grep_app`: tool `searchGitHub`.

A direct call is allowed only when the exposed name matches `mcp_<server>_<tool>` exactly, keeping
case and `-`. Ellipsized, collision-suffixed and look-alike names are refused.

A server gateway tool named `mcp_<first word of the server name>` (the proxy from
`maho-ext-mcp/src/expose/proxy.rs:99`) follows these rules:

- `op: "search"` and `op: "describe"` are allowed for an allowlisted server only;
- `op: "call"` is allowed only when `tool` names an allowlisted tool **of that same server**.

`mcp_list_resources` and `mcp_read_resource` are allowed only when their `server` argument names
`context7` or `grep_app`. A missing `server` argument is refused.

The reasoning: any other MCP server may be a local process that writes outside every session
policy. When in doubt, the call is refused.

Refusal message: the text must start with the code (`memory_write_denied: ` or
`effect_tools_denied: `). It must name the refused tool and state the session's policy
(`memory_write=deny` or `effect_tools=deny`). For effect denial it also says that memory writes are
still allowed. Write your own sentences.

**Shell commands in general.** The old build had **no** parser that classifies shell commands as
mutating or read-only. Its rules were: the whole shell family is excluded and refused; any shell
command that names the memory root path is refused; client-submitted user bash is refused
(§2.7). Do not invent a command classifier. A relative path or `$HOME` defeats path matching,
which is why the whole family is withheld.

### 4.5 Memory commands

These rules apply to the memory extension's own commands **in a memory-write-denied session**. The
command fails, and the UI shows an error notification whose text begins with `memory_write_denied: `
and names `/<command>`. Read-only forms run normally.

| Command (HEAD) | Allowed forms | Refused forms |
| --- | --- | --- |
| `/memory` | no argument, `status`, `stats`, `engine`, `search <query>` | `forget`, `update`, `prune`, `import-legacy` (with or without `--dry-run`), anything unknown |
| `/reflect`, `/dream` | none | all |

In an effect-tool-denied session, all memory commands are allowed.

### 4.6 Background lanes

The facts lane and the reflection/dream lanes turn a session's transcript into memory commits. In a
memory-write-denied session, `Engine::on_settled` (`engine_session.rs:502-540`) must not start the
facts lane and must not reserve a reflection run. Compaction and shutdown hand-offs
(`on_compact`, `on_shutdown`) must not enqueue the session either. Earlier transcripts of
non-denied sessions are unaffected.

---

## 5. Host command gate (`maho-cli`)

The gate is installed by §2.7. It is a pure function of (memory denied, effect denied, command
name, argument string, `source` of the registering extension). It returns `None` (the command may
run) or `Some(reason)`.

- **Memory writes denied.** These are allowed:
  - `/tasks`, `/history` and `/rules` with any arguments;
  - `/hooks` with no argument, `list` or `diagnostics`;
  - the read-only memory forms of §4.5.

  Everything else is refused with reason prefix `memory_write_denied: `. Examples: `/todo` (its
  `export` writes any path), `/loop`, `/files`, `/hooks trust|enable|disable|reload`, and any
  unknown command.
  The allowed command names and forms here and in §4.5 are an **interface fact**: they are the
  set supervisors of the previous build relied on being usable in a restricted session, kept
  unchanged for compatibility.
- **Effect tools denied.** The same allowlist plus every memory command (`/memory` with any
  subcommand, `/reflect`, `/dream`). Everything else is refused with reason prefix
  `effect_tools_denied: `.
- **Both denied.** The memory-write rule applies, so the stricter prefix wins.
- **Source check.** An allowlisted name is allowed only when the extension that registered it has
  source `builtin` (`default_extensions.rs:83-86`). The same name registered by a user, project or
  inline extension is refused under the active role's prefix.

The prompt that dispatched the refused command fails with the reason. The core already does this
at `agent_session.rs:14900-14904`.

Check at implementation time that `/tasks`, `/history`, `/rules` and `/hooks` exist under those
names in HEAD. Drop missing names rather than inventing commands.

---

## 6. Capability advertisement

Keep `memory_write_deny`, `memory_write_deny_effects`, `effect_tools_deny` and `tools_exclude`
advertised (`multi_session_host.rs:909-912`). Ferryx requires them, and the test at `:5259-5269`
asserts them. Each capability may stay advertised only because §2-§5 make it true. Update the doc
comments at `custom_capability.rs:74-97` so they describe this build:

- the effect set names `maho-memory` (not an older crate);
- the recommended additions from §2.4 are listed;
- the memory write tools are `retain`, `memory_forget` and `memory_apply_patch`;
- for effect denial, no "memory MCP server" is allowed (see Open question 2).

**Classic or single-session builds without memory.** If the mount cannot honour a policy, it must
refuse the open (§2.5.2). It must never open the session without the restrictions.

---

## 7. Error and refusal summary (interface facts)

| Situation | Surface | Text begins with |
| --- | --- | --- |
| Bad value or bad `tools_exclude` shape | `open_session` error | `invalid_session_context: ` (existing) |
| `tools_exclude` names an unknown non-`mcp_` tool | `open_session` error | `invalid_session_context: tools_exclude names no registered tool: ` |
| Deny requested but memory could not bind | `open_session` error | `invalid_session_context: ` |
| Switch across roles or identities | `switch_session` error | `invalid_session_context: switch_session ` |
| Refused tool call | tool result (blocked) | `memory_write_denied: ` / `effect_tools_denied: ` |
| Refused slash command | prompt error / UI error notification | `memory_write_denied: ` / `effect_tools_denied: ` |
| Client user bash in a restricted role | `bash` RPC error | `bash_excluded: ` (existing) |
| Write/edit under the memory root in a denied session | tool error from filesystem policy | `memory_write_denied: ` |

---

## 8. Tests for §1-§7 (new; write from these cases)

Put the host tests in `crates/maho-cli/src/cli/session_role_policy.rs` (unit) and in a new
integration test under `crates/maho-cli/tests/` that mounts a session through the multi-session
host. That test uses `maho-test-support` faux sessions so that no network is needed. Put the memory
tests in `crates/maho-memory/src/write_guard.rs`. No sleeps: wait on the open response or on the
session event.

Host resolution:

- **H1.** Given no entries and context `{memory_write: deny, tools_exclude: "bash,edit"}`, when
  resolved, then memory writes are denied, the exclusions are {bash, edit}, and the entry to record
  is `{"memoryWrite":"deny","toolsExclude":["bash","edit"]}`.
- **H2.** Given that recorded entry and an empty context, when resolved, then the same policy comes
  back, nothing new is recorded, and the effective context contains `memory_write=deny` and
  `tools_exclude=bash,edit`.
- **H3.** Given a deny entry followed by `{"memoryWrite":"allow","toolsExclude":[]}`, when resolved,
  then memory writes are still denied.
- **H4.** Given only a `memory-binding` entry with `memoryWrite: "deny"`, when resolved, then
  memory writes are denied and the exclusion list contains `memory_apply_patch`, `retain`, `bash`,
  `eval`, `apply_patch`, `workflow`, `task_*` and `team_*`.
- **H5.** Given a user message whose text is a JSON policy entry with `allow`, when resolved, then
  nothing changes.
- **H6.** Given context `effect_tools: deny`, when resolved, then the exclusions contain the whole
  effect set and do not contain `retain` or `memory_apply_patch`. The record carries
  `"effectTools":"deny"`. An unrestricted record has no `effectTools` key.
- **H7.** Given values `allow`, `Deny` or an empty string for either key, when validated, then the
  error starts with `invalid_session_context: `.

Host mount (integration):

- **H8.** Given `tools_exclude: "bash,no_such_tool,mcp_late"`, when opened, then the open fails
  with `... no registered tool: no_such_tool` and the session file has no `maho.session-policy`
  entry.
- **H9.** Given `memory_write: deny` with memory disabled in config, when opened, then the open
  fails with `invalid_session_context: `.
- **H10.** Given `memory_write: deny` with memory on, when opened, then `get_all_tools()` contains
  none of the effect set or memory write tools and still contains `read`, `write`, `recall` and
  `memory_search`. The session file holds a policy entry and a binding entry with
  `memoryWrite: "deny"`.
- **H11.** Given the H10 session, when it is reopened by path with no context, then the tool list is
  the same and a client `bash` command fails with `bash_excluded: `.
- **H12.** Given the H10 session, when `new_session` runs, then the new file contains the same
  policy entry and the exclusions still apply.
- **H13.** Given a memory-denied runtime, when it switches into an unrestricted session file, then
  the switch fails with an error beginning `invalid_session_context: switch_session ` that names
  both roles. The same is true for effect-tool mismatches and for a target bound to another identity. A target
  with the same role is accepted.
- **H14 (completeness guard).** Given an unrestricted session with all builtin extensions, when its
  registered tool names are listed, then every name is either in the effect set (or matches a
  prefix) or appears in an explicit "not an effect" list kept in the test. An unclassified name
  fails the test, so a newly added tool cannot silently escape the policy.

Gate:

- **G1.** Memory denied: `/memory search x` passes; `/memory prune`, `/reflect`, `/todo export /tmp/x`
  and `/unknown` are refused with `memory_write_denied: /...`.
- **G2.** Effect denied: `/memory prune`, `/reflect` and `/hooks list` pass; `/todo`, `/loop` and
  `/hooks trust x` are refused with `effect_tools_denied: `.
- **G3.** Both roles: `/reflect` is refused with the `memory_write_denied: ` prefix.
- **G4.** `/tasks` registered by a non-builtin source is refused in either role; in an unrestricted
  session every command passes.

Memory (C10):

- **M1.** In a denied profile, the memory extension registers no `retain`, `memory_forget` or
  `memory_apply_patch`.
- **M2.** Guard: `retain`, `Memory_Apply-Patch`, `bash`, `task_send`, `mcp_localfs_create_file`,
  `mcp_context7_resolve_library_id` (underscore look-alike) and `mcp_context7_resolve-library-id_9f3c` are refused
  with `memory_write_denied: `. `mcp_context7_query-docs`, `mcp_grep_app_searchGitHub`, `read` and
  `recall` pass.
- **M3.** Gateway: `mcp_context7 {op: call, tool: query-docs}` passes;
  `mcp_grep {op: call, tool: query-docs}` is refused; `mcp_docs {op: search}` is refused;
  `mcp_read_resource {server: localfs}` is refused; `mcp_list_resources {}` is refused.
- **M4.** In an effect-denied profile, `retain` and `memory_apply_patch` pass, while `bash`, `eval`,
  `team_create` and `mcp_localfs_create_file` are refused with `effect_tools_denied: `.
- **M5.** In a denied profile, a `write` to `<memory root>/agents/x/repo/a.md` is refused by the
  filesystem policy, and a `write` to `./notes.md` passes.
- **M6.** Binding at session start: a denied profile writes the binding entry before any prompt,
  with `memoryWrite: "deny"`. An unrestricted profile still binds lazily, with no marker.
- **M7.** Any earlier denied binding keeps the session denied, even when a later binding has no
  marker.
- **M8.** In a denied session, settling N times (N ≥ the facts debounce) starts no facts lane and no
  reflection reservation (assert through the lane's queue directory staying empty).

**Real-surface check (B6/C10).** Start `mhc --mode rpc --multi-session` in a scratch directory with
memory on, and send line-delimited JSON:

1. Send `{"type":"open_session","cwd":"<dir>","context":{"memory_write":"deny"}}`. Expect success.
2. Send `{"type":"bash","sessionId":"<id>","command":"echo hi"}`. Expect an error starting with
   `bash_excluded:`.
3. Send `{"type":"prompt","sessionId":"<id>","message":"/memory prune"}`. Expect an error starting
   with `memory_write_denied:`.
4. Open the session JSONL file. Expect one `maho.session-policy` entry with `"memoryWrite":"deny"`
   and one `memory-binding` entry with `"memoryWrite":"deny"`.
5. Close the session. Reopen it with `{"type":"open_session","sessionPath":"<file>"}` and no context,
   then repeat steps 2 and 3. Expect the same refusals.
6. Send `open_session` with `"context":{"tools_exclude":"no_such_tool"}`. Expect
   `invalid_session_context: tools_exclude names no registered tool: no_such_tool`.

---

## 9. Owner-memory requests: surface (C9)

The supervisor (the human owner's client, for example Ferryx) uses these requests to teach, forget
or correct memory explicitly. They are **not tools**: model or worker output can never invoke one.
They arrive as the existing RPC command
`{"type":"extension_request","sessionId":"<id>","name":"<name>","data":{...}}`.
They act on the memory identity bound to **the session the request was routed to**. A request never
names another session.

Request names (interface facts): `memory_receipts`, `memory_forget`, `memory_correct`.
Capabilities: `memory_receipts` covers teach/get/list; `memory_forget` covers both forget and
correct. There is no separate correct capability.

**Where:** a new module `crates/maho-memory/src/owner_requests.rs` (proposed). It is registered from
`MemoryExtension::register` (`extension.rs:638`) with `api.rpc_handle(name, handler)` for all
three names, but only when the git engine is on (`engine.is_on()`). When the handlers are not
registered, the existing typed fallback answers `memory_unavailable`
(`connection_handler.rs:1738-1742`). Keep that fallback.

The handler finds its session through the session id captured at the session-start event. When the
session is not bound yet (HEAD binds lazily), it binds the session by the same rule the first turn
uses (`engine_session.rs:273-311`) before acting. If the session cannot be bound, the handler fails
with `memory_unavailable`.

### 9.1 Requests (field names are interface facts)

Unknown fields are rejected. `data: null` counts as `{}`.

**`memory_receipts`** takes `action`, which defaults to `list`:

- `{"action":"teach","sourceId","text"}` stores one owner-authored item;
- `{"action":"get","sourceId"}` or `{"action":"get","receiptId"}` (exactly one of the two) reads
  one receipt;
- `{"action":"list","limit"?}` reads receipts. `limit` is an integer from 1 to 1000, default 100,
  and the newest `limit` receipts are returned in chronological order;
- any other `action` is `invalid_request`.

**`memory_forget`**: `{"sourceId", "receiptId" | "text", "reason"?}`. Exactly one of `receiptId`
and `text` must be given.

**`memory_correct`**: `{"sourceId", "receiptId" | "text", "replacement", "reason"?}`.

`sourceId` is always the id of the owner message that carries this request.

Field rules (interface facts):

- Text values are trimmed, and line endings are normalised to `\n`. A value that is blank after
  that is rejected.
- Rejected: a value containing NUL; a `sourceId` or `receiptId` longer than 512 characters or
  containing any control character; `text` or `replacement` longer than 8000 characters; `reason`
  longer than 400 characters; and any non-string where a string is expected.

### 9.2 Responses

Every success response includes `"identity": "<bound identity>"`.

| Request | Success data |
| --- | --- |
| teach | `{"receipt": <view>, "changed": bool, "identity"}` |
| get | `{"receipt": <view> or null, "identity"}` |
| list | `{"receipts": [<view>...], "identity"}` |
| forget | `{"receipt": <view>, "changed": bool, "possibleRestatements": [<repo-relative path>...], "identity"}` |
| correct | `{"corrected": <view of the closed receipt>, "receipt": <view of the replacement>, "changed": bool, "possibleRestatements": [...], "identity"}` |

`changed` is false for an idempotent replay that wrote nothing.

A receipt view is a JSON object assembled from that receipt's events. The proposed keys are
`receiptId`, `sourceId`, `sessionId`, `text`, `textSha256`, `supersedes`, `acceptedAt`,
`persisted` (`{at, commit, path}` or null), `applied` (`[{sessionId, at, commit}]`), and `closed`
(`{event, at, bySourceId, commit, replacedBy, reason}` or null). See Open question 3: confirm
against the fields Ferryx reads.

### 9.3 Errors

Each failure carries its code as the RPC `errorCode` (interface facts). The handler returns a
classified `ExtensionFailure`, and its code already travels as `errorCode`
(`connection_handler.rs:1744-1747`).

| Code | When |
| --- | --- |
| `invalid_request` | shape or limit violation, unknown action, both or neither of `receiptId`/`text`, a replacement that restates the corrected content, content that has no non-blank line |
| `memory_unavailable` | no handler, or no identity can be bound |
| `memory_write_denied` | teach, forget or correct in a memory-write-denied session (§4.2 rule). get and list stay allowed |
| `receipt_not_found` | `receiptId` is unknown, or the receipt carries no taught text |
| `receipt_closed` | a correct names a receipt that another source already closed (a forget of an already closed receipt instead returns it with `changed:false`) |
| `source_conflict` | `sourceId` already started a receipt with different text, or a correct's `sourceId` already names a receipt that is not this correction's replacement |
| `memory_write_failed` | git write or commit failed. The repository is restored to clean |
| `memory_storage_failed` | the receipt or suppression store cannot be read or written |
| `memory_content_retained` | forget/correct could not remove every exact restatement (§10.3). The message lists the paths, the suppression is still recorded, and the receipt stays open |

---

## 10. Owner-memory behaviour

### 10.1 Stores (on-disk interface facts; existing user stores already contain them)

Both stores live in the identity's runtime directory,
`<memory root>/agents/<identity>/runtime/`, outside the git repository:

- `owner-receipts.jsonl`: append-only, one JSON object per line. Every line has `"v":1`, `at`
  (RFC 3339 UTC with milliseconds), `receiptId` and `event`. The event-specific fields, as observed
  in real stores, are:
  - `accepted`: `sourceId`, `sessionId`, `text`, `textSha256` (lowercase hex SHA-256 of the
    canonical text without a trailing newline), and optionally `supersedes`;
  - `persisted`: `commit`, `path`;
  - `applied`: `sessionId`, `commit`;
  - `forgotten` or `corrected`: `sourceId`, `commit` (may be absent), optionally `reason` and
    `replacedBy`, and for a text-target close also `text`.
- `suppressions.jsonl`: append-only. Every line has `"v":1`, `at`, `id`, `kind`, `text`,
  `receiptId` and `sourceId`. `kind` is one of:
  - `forget` and `correct`: `text` is one normalised line and `id` starts with `sup_`;
  - `lift`: `text` is a normalised line that is no longer suppressed;
  - `purged`: written after a removal; `text` is empty, `id` starts with `purge_`, and the line
    carries `retainedDigest`.

  Readers ignore kinds they do not know.

These file names must not collide with the run-receipt journal `<runtime>/receipts.jsonl`
(`crates/maho-memory/src/receipts.rs:299`). That is a different file, and it stays as it is.

Receipt ids have the form `rcpt_` followed by 24 lowercase hex digits. **Lookups must use stored
fields and must never recompute an id.** A teach finds an existing receipt by the `sourceId` of its
`accepted` line. A text-target forget or correct finds an earlier close by (`event`, `sourceId`) on
a close line that has no `accepted` line. As a result, receipts written by older builds keep
working whatever id function the new code uses for new receipts. For new ids, use a deterministic
hash of a domain-separated string of your choice.

Taught items are stored in the repository at `system/owner/<receiptId>.md` (interface fact: these
files exist in user repositories). The frontmatter `description` is
`Owner-taught memory <receiptId>`, and the body is the text followed by a newline. Under `system/`
they are projected into every later prompt.

Text normalisation for suppression, in our own definition:

1. split into lines and drop blank lines;
2. for each line, remove leading list or quote markers and markdown emphasis characters, collapse
   whitespace, lowercase, and strip trailing punctuation.

A line **restates exactly** when its normalised form equals a suppressed line. It **contains** a
suppressed line when the suppressed normalised text is a substring of its normalised form.

### 10.2 Teach

The order of operations is:

1. If an `accepted` line already exists for `sourceId`:
   - with a different `textSha256`, the request fails with `source_conflict`;
   - if the receipt is closed or already persisted, the stored view is returned with
     `changed:false`. A closed receipt is never revived.
2. Otherwise append `accepted`.
3. Under the identity's memory writer lock (the same lock `memory_apply_patch` takes), re-read the
   receipt; a forget that closed it in the meantime wins.
4. If `system/owner/<id>.md` is already committed (a crash happened before `persisted`), reuse that
   commit. Otherwise write and commit the file.
5. Then lift every suppression whose line exactly equals a taught line, by appending `lift`. This
   happens only after the commit, never for the receipt's own closing suppression, and never for a
   correction's replacement.
6. Append `persisted` with `commit` and `path`.

A crash between steps leaves the receipt `accepted`. A retry with the same `sourceId` finishes it
without making a second commit.

### 10.3 Forget

1. Resolve the target.
   - A `receiptId` must exist. If it is already closed by this `sourceId`, or the request is a
     forget of an already closed receipt, return it with `changed:false`. If it is closed by
     another source and this request is a correct, fail with `receipt_closed`.
   - With `text`, a new text-target close is used (see §10.1 lookup).
2. Under the writer lock, append one suppression line (`forget`, or `correct` for a correction) for
   each normalised line of the content, **before** removing anything.
3. Check that the repository is clean. Then remove content from the tracked `.md` files at HEAD:
   - delete the taught file;
   - drop every body line that restates the content exactly;
   - if a frontmatter `description` restates it exactly, replace it with the neutral description
     `Memory notes` (interface fact; already present in user repositories).

   Files that are never edited:
   - another receipt's `system/owner/` file;
   - a file whose frontmatter has `read_only: true`;
   - a file without frontmatter;
   - a file that is not valid UTF-8 (inspect it through a lossy decode);
   - a file that cannot be read.

   If such a file restates the content exactly, or may do so (unreadable), it goes to the
   *retained* list. Files that only **contain** the content inside a longer line ("Never use X" for
   "Use X") are kept and listed in `possibleRestatements`.
4. Plan every edit before the first write. Make one commit. If any write or the commit fails,
   restore every planned path, so the repository is clean again, and fail with
   `memory_write_failed`.
5. If the retained list is not empty, fail with `memory_content_retained` naming the paths. The
   suppression stays recorded, the receipt stays open, and a later retry can finish.
6. Otherwise append the close event (`forgotten` or `corrected`) with `commit` (absent if nothing
   needed removing), `reason`, and `text` for a text target.
7. After any removal commit, the next turn of every session bound to this identity, whether live or
   resumed, projects the post-forget tree. No session keeps a stale projected copy.

A forget is not erasure. git history, the plaintext stores and existing transcripts still hold the
text. Say this in the user-facing docs; do not add a test that pins the wording.

### 10.4 Correct

1. Load the old content, either from the receipt or from `text`.
2. If any normalised line of `replacement` equals a normalised line of the old content, fail with
   `invalid_request`.
3. If `sourceId` already has an `accepted` receipt that is not (`supersedes` = this target and the
   same replacement hash), fail with `source_conflict`. This is checked **before** anything is
   removed.
4. Close the target as in §10.3 with event `corrected` and `replacedBy` = the replacement receipt
   id.
5. Teach the replacement as in §10.2 with `supersedes` = the closed id, and **without** the lift
   step.

### 10.5 Applied marks

At `before_agent_start`, for each persisted, open receipt whose text occurs verbatim in the system
prompt being sent, and that has no `applied` mark for this session yet, append `applied` with the
session id and the repository HEAD. This means only that the text reached the prompt. It does not
mean the model obeyed it. A failure is reported as a warning diagnostic and never blocks the turn.

### 10.6 Suppression is honoured by writers that run without the owner

Before a lane writes anything, it reloads `suppressions.jsonl` under the writer lock. A line that
restates or contains a suppressed line, and that has not been lifted, is withheld from:

- facts-lane records (`facts_lane.rs`, `facts_commit.rs`);
- lines added by a reflection or dream run (`reflection_lane.rs` and its integration step);
- recall and nudge hints shown to the model (`kibitzer.rs`, `recall_wire.rs`);
- the transcript text handed to the facts child. Strip such lines from text entries and keep entry
  ids and ranges, so the batch is still consumed.

If the store cannot be read, the facts and reflection lanes skip that run and the nudges are
withheld, and a warning is emitted. Do not fall back to writing unfiltered.

The `memory_apply_patch` tool of a write-enabled session is **not** filtered. The owner may
deliberately re-teach the content.

---

## 11. Recommendation on C9: restore, don't un-advertise

Restore the handlers (§9-§10). The capabilities are part of the Ferryx supervisor contract
(`multi_session_host.rs:5259-5269`). The stores already exist in user data (165 identities on the
owner's machine hold `owner-receipts.jsonl`), so dropping the feature would orphan that data.

If the handlers cannot land in the same change, the interim fix is to remove
`MEMORY_RECEIPTS_CAPABILITY` and `MEMORY_FORGET_CAPABILITY` from the advertised list and adjust the
`:5259-5269` test. Do **not** ship a state where a capability is advertised and every call fails.

Name clash note: the mnemopi **tool** `memory_forget` (`extension.rs:29`) and the RPC **request**
`memory_forget` share a name and live in different namespaces (tool registry and extension-request
handlers). Keep both. The tool is excluded in memory-write-denied sessions (§4.1). The request is
refused there with `memory_write_denied` (§9.3).

---

## 12. Tests for §9-§11 (new)

Put them in `crates/maho-memory/src/owner_requests.rs` (unit, using a temp memory root with an
initialised identity repo), plus one RPC-level test in `crates/maho-rpc/tests/` or
`crates/maho-cli/tests/` through `extension_request`.

- **O1.** Given a bound session, when `teach {sourceId: s1, text: "Use host A."}` runs, then
  `system/owner/<id>.md` is committed, the receipt has `accepted` and `persisted`, `changed:true`,
  and `identity` is set.
- **O2.** When O1 is repeated, then `changed:false` and there is no new commit. Given the same
  `sourceId` with other text, the request fails with `source_conflict`.
- **O3.** Given O1, when the next turn's system prompt contains the text, then one `applied` line is
  recorded for that session. A second turn adds nothing.
- **O4.** Given O1 and a note file whose body has the line "- use host a" and another line "Never
  use host A.", when `forget {sourceId: f1, receiptId}` runs, then the owner file is deleted, the
  exact line is dropped, the "Never ..." line remains and its path is in `possibleRestatements`,
  one commit is made, and the receipt is `forgotten`.
- **O5.** Given a `read_only: true` file that restates the text, when forget runs, then the request
  fails with `memory_content_retained` naming it, the suppression line exists, and the receipt has
  no close event.
- **O6.** Given a write fault injected on the second planned write, when forget runs, then it fails
  with `memory_write_failed` and `git status` is clean.
- **O7.** When `correct {sourceId: c1, receiptId, replacement: "Use host B."}` runs, then the old
  receipt is `corrected` with `replacedBy`, and the new receipt is persisted with `supersedes`. A
  replacement equal to the old text fails with `invalid_request`.
- **O8.** Given a suppression of "use host a", when a facts batch proposes "Use host A." and
  "Use host A on Fridays", then neither is committed. After `teach` of "Use host A." (new source),
  the suppression is lifted and a later facts record of it is allowed.
- **O9.** In a memory-write-denied session, teach, forget and correct fail with
  `memory_write_denied`, while get and list succeed.
- **O10.** With memory disabled, `extension_request memory_receipts` returns `errorCode`
  `memory_unavailable`.
- **O11.** An existing store written by an older build (the fixture is built by hand from the §10.1
  shapes, with ids not derived by the new function) works: get by `sourceId` returns it, a teach
  replay is idempotent, and a forget by `receiptId` closes it.
- **O12.** Validation: unknown field, `limit: 0`, `limit: 1001`, a blank `text`, a 513-character
  `sourceId`, and both `receiptId` and `text` each fail with `invalid_request`.

**Real-surface check (C9).** Start `mhc --mode rpc --multi-session` with memory on and open a
session. Then:

1. Send `{"type":"extension_request","sessionId":"<id>","name":"memory_receipts","data":{"action":"teach","sourceId":"m1","text":"Deploy from host A."}}`.
   Expect success with `receipt.persisted`.
2. Send a `prompt`. Expect `system/owner/<id>.md` in the identity repository and an `applied` line
   in `owner-receipts.jsonl`.
3. Send `memory_forget` with `{"sourceId":"m2","receiptId":"<id>"}`. Expect success. The file is
   gone, `suppressions.jsonl` has a `forget` line, and `memory_receipts` `{"action":"get","sourceId":"m1"}`
   shows `closed.event == "forgotten"`.
4. Open a second session with `context.memory_write = "deny"` and repeat step 1. Expect
   `errorCode: "memory_write_denied"`.

---

## Leak self-check

- [x] No fenced code block holds Rust, TypeScript or JS from the SUL tree. This file has no code
  blocks at all. JSON appears only as RPC request examples and as on-disk record shapes taken from
  real user files.
- [x] No sentence translates or paraphrases a SUL comment, doc comment or prompt. The behaviour is
  described from observed contracts, in new wording. Refusal messages are specified only by their
  required prefix and facts.
- [x] Lists that look like a constant table are marked as interface facts: the effect-set tool
  names (already published in the MIT capability docs `custom_capability.rs:78-97`), the MCP
  allowlist, error codes, context keys, custom entry types and fields, store file names, record
  fields, and the neutral description string. The command allowlist is restated against HEAD's
  command set rather than copied, and HEAD's `/memory` subcommands differ from the old ones.
- [x] Proposed identifiers are neutral: `session_role_policy.rs`, `write_guard.rs`,
  `owner_requests.rs`, `denies_memory_writes`, `denies_effect_tools`. No OmO persona or mode names
  are used.
- [x] OmO-original features: per the owner's exception, the owner-memory receipts feature is
  specified. The receipt-id function, the view layout and the commit subjects are deliberately
  **not** carried over; new designs are specified instead (lookup by stored fields, a proposed view
  shape).

## Open questions

1. **Effect set additions.** Should `browser`, `git_bash`, `session_send`, `team`,
   `schedule_prompt` and `schedule_wakeup` join the effect set (§2.4)? Recommended: yes. Adding
   them changes what `memory_write_deny_effects` promises, so Ferryx should be told.
2. **Memory MCP server under `effect_tools=deny`.** The old build allowed the tools of its own memory
   MCP server in effect-denied sessions. HEAD's `--memory-mcp` / `--omo-memory-mcp` server is a
   different store (mnemopi). Recommended: allow none. Native memory tools cover memory writes, and
   any `mcp_*` memory server is refused like other local servers.
3. **Receipt view shape.** Which keys does the Ferryx client read from `receipt`, `corrected` and
   `receipts[]`? The proposed shape in §9.2 is new. If Ferryx depends on specific keys, the owner
   should list them, and they become interface facts.
4. **Mnemopi-only memory.** If the git engine is off but mnemopi memory is on, should
   `memory_write=deny` be accepted, with the binding requirement waived and the `retain` and
   `memory_forget` exclusions still applied? Recommended: no. The open stays fail-closed until a
   binding exists.
5. **Filesystem guard scope.** §4.3 guards the whole memory root plus the mnemopi data directory.
   The old build guarded only the bound identity's root. The wider scope is stricter and also
   protects other identities. Confirm.

## Leak review (2026-12-10)

Reviewer: clean-room spec reviewer (separate session from the writer). Compared against
`crates/omo/components/maho-omo-memory/src/{write_policy.rs,owner_memory.rs}`,
`crates/omo/components/maho-omo-memory/tests/supervisor_memory_contract.rs` and the old
`maho-cli/src/cli/{session_policy.rs,host_runtime.rs}` in the pre-removal tree. Owner exception
applied: capability strings, context keys/values, error codes, custom entry types, request names,
store file names and record fields are interface facts.

| Checklist item | Result |
| --- | --- |
| No fenced code block from the SUL tree | pass (no fenced code at all) |
| No translation/paraphrase of SUL comments, doc comments or prompts | **fixed**: §3 quoted the old build's `switch_session` refusal sentences verbatim ("would cross session roles", "target is bound to memory identity B, this session to A"), and test H13 pinned the first. Both are now specified as the interface prefix `invalid_session_context: switch_session ` plus required facts, with the wording left to the implementer. `tools_exclude names no registered tool: ` is kept: the same text is already asserted by MIT HEAD code (`crates/maho-rpc/src/rpc_input_validation.rs`). Other prose passes. |
| No SUL constant table mirrored row-for-row unless marked | **fixed (marking)**: the §5/§4.5 command allowlist (`/tasks`, `/history`, `/rules`, `/hooks` list/diagnostics) is the same set as the old write-policy allowlist; it is kept for supervisor compatibility and is now explicitly marked as an interface fact. The effect set (§2.4), MCP allowlist, and the §9.1 field limits (512/8000/400, list 1..1000 default 100, equal to the old owner-memory constants) were already marked as interface facts. |
| No SUL test vectors reused as test values | **fixed**: M2/M3/M4 used `mcp_fs_write_file`, `mcp_context7_query_docs` and `mcp_context7_query-docs_1a2b`, which are vectors from the old write-policy unit tests, and `Memory-Apply-Patch` was close to the old case-folding vectors. Replaced with `mcp_localfs_create_file`, `mcp_context7_resolve_library_id`, `mcp_context7_resolve-library-id_9f3c`, `Memory_Apply-Patch` and server `localfs`. The owner-memory sample texts ("Use host A.", "Deploy from host A.") do not occur in the old tests. |
| No proposed identifier is an OmO-internal name | pass (`session_role_policy.rs`, `write_guard.rs`, `owner_requests.rs`, `denies_memory_writes`, `denies_effect_tools`; the old module was `session_policy.rs`/`write_policy.rs`/`owner_memory.rs`, and the spec already warns not to reuse the deleted name) |
| OmO-original features | present by owner exception only (owner-memory receipts) |

Changes made: §3 switch-guard error wording, H13 expectation, M2/M3/M4 test values, interface-fact
note on the command allowlist in §5.
