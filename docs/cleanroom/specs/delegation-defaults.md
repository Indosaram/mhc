# Spec: delegation defaults and compatibility (eval bridges, built-in agents and categories, legacy names)

Clean-room behaviour spec for the MIT tree. It restores what users and the shipped skills lost when
the OmO delegation engine was removed: eval-cell delegation (`agent()`, `output()`, `handle()`,
`wait()`, workpool handles), the four built-in subagent types, the ten built-in categories, and the
tool/argument names the skills still call. Exception to README rules 3/4 (decided by the repository
owner): these features are specified even where they are OmO-original; externally visible names are
kept verbatim, internal identifiers stay neutral.

| Defect id | What | Section |
| --- | --- | --- |
| A4 | Eval `agent()`/`output()` bridges send argument names the task tools reject; no eval handle host, so `handle()`, `agent(..., {handle:true})` + `wait()` and workpool handles fail | §2 |
| A5 (tool/argument compatibility half) | Skills call `task`/`task_output`/team tools with old names and arguments | §3 (decision table §3.5, skill edits §3.6) |
| A6 = D7 (agents) | Built-in subagent types `explore`, `librarian`, `plan-consultant`, `plan-reviewer` gone | §4 |
| A6 (categories) | Built-in categories `quick`, `unspecified-low`, `unspecified-high`, `deep-low`, `deep-high`, `ultrabrain`, `architect`, `visual-engineering`, `artistry`, `writing` gone; no default when the user configured none | §5 |
| — | Parts deliberately not restored as they were | §6 |

Owner crates: `maho-task` (most of the work), `maho-codemode` (bridges), `maho-team` (member
shape alias), `maho-workpool` (workpool handle kind), `maho-model-select` +
`maho-ext-recommended-models` (lane data, both MIT), `maho-config` (no new keys, see §5.6), shipped
skill text under `assets/omo-latest/skills/`.

Related specs that stay authoritative for their own area: `task.md` (task tool, records, results),
`task-control.md` (`task_send`, `task_cancel`), `team.md` (team runtime), `workpool.md`,
`workflow-dag.md` (node `load_skills` lookup, §3.2), `model-selection.md` §5 (delegated model
resolution; this spec supplies the "Phase 2 data" that §5.4 leaves open). Overlap with defect A12
(per-task `load_skills`, `tools`, `apply`/`merge`, `task_summary`, `description`): this spec makes
those **argument names accepted** and fixes the minimal behaviour of `load_skills`,
`task_summary` and `description` (§3.2); `tools`/`apply`/`merge` behaviour belongs to the A12 spec.

All HEAD citations are `/home/projects/mhc-wt/omo-regressions` at the time of writing.

---

## 1. Current state (HEAD) in one paragraph

`maho-task` registers `task`, `task_output`, `task_list`, `task_resume`, `task_cancel`,
`task_send` (`crates/maho-task/src/extension.rs:28-35`). `task` needs `task`
(`extension.rs:366`), picks the agent with `agent`, the background mode with `background`
(`extension.rs:608-619`); `task_output` needs `id` and only knows `wait`/`timeout_ms`
(`extension.rs:528-575`). Bundled agents are only `task` and `scout`
(`crates/maho-task/src/agents.rs:53-56`). A category exists only when written under `categories`
in `omo.jsonc`; otherwise `choose_model` fails with "no categories are configured"
(`crates/maho-task/src/models.rs:191-230`). The codemode agent bridge sends
`{"prompt", "run_in_background", "subagent_type"}` (`crates/maho-codemode/src/bridges/agent_bridge.rs:137-147`)
and expects `task_id` = `st_<hex>` plus `run_epoch` in the result details (`agent_bridge.rs:194-240`);
the output bridge sends `{"task_id"|"name", "mode"}` (`crates/maho-codemode/src/bridges/output_bridge.rs:75-86`).
Nobody calls `ExtensionApi::provide_eval_handle_host` (`crates/maho-ext-api/src/types.rs:6099`),
so every agent/workpool handle operation ends in "eval handle unavailable: no registered host"
(`crates/maho-codemode/src/bridges/eval_handle_bridge.rs:28`). Team tools are `team_create`,
`team_members`, `team_message`, `team_wait`, `team_stop`, `team_task_create|list|get|update`
(`crates/maho-team/src/tools.rs:14-24`). `workflow` nodes and `workpool` agents already use
`prompt` / `subagent_type` / `load_skills` and translate to the task item fields
(`crates/maho-workflow/src/addon.rs:80-98`, `crates/maho-workpool/src/extension.rs:77-96`).

---

## 2. A4 — eval kernel delegation bridges and the eval handle host

User-visible goal: inside a js eval cell, these work again with no extra configuration:

- `await agent(prompt, {agent?, model?, label?, schema?, tools?, isolated?, apply?, merge?})`
  (foreground) returns `{text, data?, parseError?, details?}` as documented in the eval prompt
  (`crates/maho-codemode/src/prompt/eval-prompt-template.txt:58`);
- `await agent(prompt, {handle: true, ...})` returns at once with `{text, id, handle, run_epoch}`;
- `await output(id, ...ids, {format?, offset?, limit?})` returns the transcript(s);
- `handle(x)` for an agent record, a workpool, or a saved `{kind, id, run_epoch}`, with
  `control.status()`, `control.output()`, `control.send()`, `control.cancel()`, `control.wait()`;
- `await wait([h1, h2], {mode?, timeout?})` over agent and workpool handles.

The kernel-side JS (`crates/maho-codemode/assets/kernels/js/handles.js`, `workpool.js`) and the
reserved-tool dispatcher (`crates/maho-codemode/src/bridges/reserved_dispatch.rs`) stay as they
are. The contract text the kernel already advertises in
`crates/maho-codemode/src/bridges/eval-virtual-schemas.json` (entries `eval:wait`,
`eval:helpers`) is the behavioural reference for §2.3–§2.4; the error codes it names are
interface facts: `eval_handle_stale`, `eval_handle_forbidden`, `eval_handle_operation_unsupported`,
`eval_pool_open`, `eval_workpool_failed`, `eval_wait_timeout`, `eval_wait_empty`,
`eval_wait_all_rejected`.

### 2.1 Agent bridge (`maho-codemode/src/bridges/agent_bridge.rs`)

Decision: the bridge sends the **current canonical** task argument names (the task tool also
accepts the old ones, §3.2, so either side alone would work; both are fixed so neither relies on
the alias).

Mapping from `agent()` options to `task` tool parameters:

| `agent()` input | `task` parameter | Rule |
| --- | --- | --- |
| `prompt` (+ schema suffix when `schema` given, unchanged) | `task` | always |
| `handle` | `background` | `true` when `handle === true`, else `false` |
| `agent` | `agent` | only when given |
| `model` | `model` | only when given |
| `label` | `name` | only when given |
| `tools`, `isolated`, `apply`, `merge` | same names | forwarded **only if the live `task` schema lists that property** (generalise the existing `isolated` capability probe at `agent_bridge.rs:92-112` to each key); a key the schema lacks is dropped and reported once through the status emitter as a warning naming the dropped keys. `merge: true/false` still maps to `"branch"/"patch"`. |

Result handling:

- Foreground (`handle` false): `text` is the child's **final answer** when the tool result
  details carry it (`details.result`, §2.1.1), else the joined text content as today. JSON
  parsing for `schema` uses that same text. Isolation recovery behaviour unchanged.
- Handle (`handle` true): accept the task id the task tool returns, not only `st_<hex>`. Valid id:
  1–64 characters from `[A-Za-z0-9_-]` (the task id alphabet, `crates/maho-task/src/ids.rs:51`).
  `run_epoch`: integer ≥ 1. Any error flag, a missing/invalid id or epoch keeps the existing
  `invalid_task_handle` failure. Output record unchanged: `{text, id, handle: "agent://<id>", run_epoch}`.
- The status emitter keeps reading `task_id`/`status`/`agent` from update details (also accept
  `id` and `agent`, already in the key lists).

#### 2.1.1 What the `task` tool must put in its result details (maho-task)

`run_task_tool` (`crates/maho-task/src/extension.rs:475-526`) keeps `details.ids` and adds:

- `details.tasks`: one object per started task, in call order:
  `{task_id, run_epoch, agent, model, background, status}` where `run_epoch` = the record's
  `runs` value at start (1 for a new task), `status` = record status string at return time.
- For a call that started exactly one task, the same fields also at top level:
  `details.task_id`, `details.run_epoch` (this is what the bridge reads).
- For a foreground single task that settled: `details.result` = the final answer text (the
  content of the task's output file, i.e. what `<task-result>` wraps), and `details.status`.

`task_resume` and a `task_send` that starts a continuation run return `details.task_id` and the
new `details.run_epoch` too.

### 2.2 Output bridge (`maho-codemode/src/bridges/output_bridge.rs`)

Each id becomes one `task_output` call with `{"id": <id>, "mode": "full"}` for `format: "raw"`
(default) or `{"id": <id>, "mode": "tail"}` for `format: "tail"`. The `st_` / `name` split at
`output_bridge.rs:78-84` is removed: HEAD ids are names, and `task_output` resolves an id or a
task name (§3.3). Offset/limit slicing, ordering and the single-vs-list return shape are
unchanged.

### 2.3 Eval handle host — agent kind (maho-task)

`maho-task` provides one host object per session through
`ExtensionApi::provide_eval_handle_host` (`crates/maho-ext-api/src/types.rs:6099`) from
`TaskExtension::register` (`crates/maho-task/src/extension.rs:870`), only when the task tools are
registered (same depth gate). It implements `maho_ext_api::EvalHandleHost`
(`types.rs:156-184`). It serves `EvalHandleKind::Agent` itself and forwards
`EvalHandleKind::Workpool` to the addon that claims it (§2.4). `Completion` refs never reach the
host (codemode keeps them).

Identity and fencing for an agent ref `{kind: agent, id, run_epoch}` against the task record
found by id **or** name in the calling session's task manager:

1. No record → snapshot phase `lost`, `host_status: "missing"`; `result` → rejected with code
   `eval_handle_lost`; `send`/`cancel`/`output` → error code `eval_handle_lost`.
2. `context.owner_session_id` differs from the record's `owner_session` → every operation
   fails with code `eval_handle_forbidden` (message names the id, never the other session id).
3. `run_epoch` < record `runs` (a newer run exists) → `watch`/`result` report phase `lost`,
   `host_status: "superseded"`, result rejected with `eval_handle_stale`; `send`, `cancel` and
   `output` fail with `eval_handle_stale`. A newer run is never cancelled or messaged through an
   old ref.
4. `run_epoch` > record `runs` → treated like case 1.

Phase mapping from `TaskStatus` (`crates/maho-task/src/record.rs:9-35`) for the current epoch:
`queued`, `running` → `pending`; `completed` → `succeeded`; `failed` → `failed`; `cancelled` →
`cancelled`; `interrupted` → `lost`. `host_status` is the status string itself.

`revision`: per ref, starts at 1 for the first snapshot the host produces and increases by one each
time phase or `host_status` changes. It never decreases within a host's lifetime.

Operations:

- `watch(refs)`: `initial` = one snapshot per ref in input order; `updates` yields a snapshot each
  time a watched ref's phase or host status changes; `close` ends the stream and drops the
  subscription. Driven by **change notifications from the task manager** (status transitions,
  a new run starting) — add a multi-subscriber change notification to `TaskManager`
  (`crates/maho-task/src/manager.rs`) that fires on every record status change and run start. No
  timers, no polling.
- `result(ref)`: for `succeeded` → fulfilled with `value` = the final answer text (string, the
  same text `details.result` carries). For `failed` → rejected `eval_agent_failed`; `cancelled`
  → rejected `eval_handle_cancelled`; `lost` → `eval_handle_lost`. Rejection `message` = the
  record's error text, else the status word; `details` = `{task_id, run_epoch, status}`.
- `send(ref, message)`: fenced as above, then the same delivery rules as `task_send`
  (`task-control.md` §1, `control::send`); returns a snapshot. When the message starts a
  continuation run, the returned snapshot's ref carries the **new** epoch so the caller can
  rebind; otherwise the same ref.
- `cancel(ref)`: fenced; pending → cancel through the same path as `task_cancel`, receipt
  `{cancelled: true, phase: cancelled}`; already settled → `{cancelled: false, phase: <current>}`
  (idempotent).
- `output(ref, {tail, offset, limit})`: text of this run's transcript (source in §3.3, mode
  `full`), split into lines. `tail` → the last `limit` lines (default 20); else from line
  `offset` (0-based, default 0) for `limit` lines (default all). Returns
  `{text, offset, total: <line count>, truncated: <returned lines < total>}`.

Errors from the host carry their machine code in `ExtensionFailure.code`
(`types.rs:794-801`). Change in codemode: `EvalHandleBridgeError::code()`
(`eval_handle_bridge.rs:38-44`) also returns the code of a `Host` failure, and the rendered
message is `<code>: <message>`, so a cell sees e.g. `eval_handle_stale: ...` the same way it
sees wait codes today.

### 2.4 Eval handle host — workpool kind (maho-workpool)

A workpool ref is `{kind: workpool, id: <pool_id "wp_<32 hex>">, run_epoch: 0}`
(`handles.js` builds it from `{pool_id}`). Wiring: `TaskAddon` (`crates/maho-task/src/extension.rs:223`)
gets one optional method by which an addon claims a handle kind and serves its operations;
`WorkpoolAddon` (`crates/maho-workpool/src/extension.rs:356,396`) claims `Workpool`. The task
host dispatches by kind; a kind nobody claims → `eval_handle_operation_unsupported`.

Fencing: pool not found → phase `lost` / code `eval_handle_lost`; pool owned by another session →
`eval_handle_forbidden`; `run_epoch` other than 0 → `eval_handle_stale`.

Phases: pool `open` (not closed yet) → `watch` and `result` fail with `eval_pool_open` (a
`wait()` on an unclosed pool would never settle); `closing` with items outstanding → `pending`;
every item finished and the aggregate produced → `succeeded` when every key succeeded, else
`failed`; `cancelled` → `cancelled`. `host_status` = pool status string, plus `done/total` item
counts (for example `closing 3/8`).

- `result`: succeeded → fulfilled, `value` = the keyed aggregate array exactly as delivered in
  the `workpool-aggregate` message details (`crates/maho-workpool/src/engine.rs:202`); failed →
  rejected `eval_workpool_failed`, `details` = that aggregate.
- `send` → `eval_handle_operation_unsupported`.
- `cancel` → the `workpool` `cancel` op; receipt as for agents.
- `output` → the text of the `inspect` op, line-sliced like §2.3.
- Change notifications come from the pool engine's state changes (yield, run end, close,
  cancel), not from polling.

### 2.5 Tests (new; `maho-codemode` bridge tests use a fake executor, `maho-task`/`maho-workpool` host tests use a fake runner)

Bridge argument names:
1. Given `agent("p", {agent:"explore", label:"L", model:"m/x"})` with a fake task tool whose
   schema has `task`, `agent`, `background`, `model`, `name`, when the bridge runs, then the
   executor receives exactly `{"task":"p","background":false,"agent":"explore","model":"m/x","name":"L"}`.
2. Given the schema lacks `tools`, when `agent("p", {tools:["a"]})` runs, then `tools` is not
   sent and one status event carries a warning naming `tools`.
3. Given `handle:true` and a fake result with details `{task_id:"FixBug-2", run_epoch:1}`, when
   the bridge runs, then it returns `{id:"FixBug-2", handle:"agent://FixBug-2", run_epoch:1}`.
   With `task_id:"bad id!"` or `run_epoch:0` it fails `invalid_task_handle`.
4. Given a foreground result whose content is a `<task-result>` envelope and `details.result =
   "{\"a\":1}"`, when `agent("p", {schema:{}})` runs, then `data` equals `{a:1}`.
5. Given `output("A", "B", {format:"tail"})`, then two calls `{"id":"A","mode":"tail"}` and
   `{"id":"B","mode":"tail"}` are made and a list of two strings is returned in input order.
   (Update the existing fixtures in `crates/maho-codemode/tests/agent_bridge.rs` and
   `tests/output_bridge.rs`, which pin the old names.)

Agent host:
6. Given a running background task `T` (epoch 1) owned by session S, when `watch([T@1])` is
   called with owner S, then the initial phase is `pending`; when the fake runner completes it,
   then exactly one update with phase `succeeded` and a higher revision arrives (await the
   update with a bounded timeout, no sleeps), and `result` is fulfilled with the final answer.
7. Given owner S2 ≠ S, every operation on `T@1` fails with `eval_handle_forbidden`.
8. Given `T` resumed (runs = 2), `cancel(T@1)` fails `eval_handle_stale` and `T` keeps running;
   `cancel(T@2)` returns `cancelled: true`; a second `cancel(T@2)` returns `cancelled: false`.
9. Given a failed task, `result` is rejected with `eval_agent_failed` and its error text.
10. Given a completed task with a 50-line transcript, `output({tail:true, limit:5})` returns the
    last 5 lines, `total: 50`, `truncated: true`.
11. Given no record `Nope`, `watch([Nope@1])` returns phase `lost`.

Workpool host:
12. Given an open pool, `watch` fails `eval_pool_open`; after `close` and all items yielding
    data, `result` is fulfilled with the keyed aggregate; with one key erroring it is rejected
    `eval_workpool_failed` carrying the aggregate.
13. `send` on a workpool ref fails `eval_handle_operation_unsupported`.

Wiring:
14. Given a session where the task extension registered, `api.runtime.eval_handle_host()`
    (`crates/maho-codemode/src/lib.rs:692`) returns `Some`; in a session past the depth limit
    (no task tools) it returns `None`.

### 2.6 Real-surface check

In an interactive `mhc` session with a usable provider, run one js eval cell:

```
const h = await agent("Reply with exactly the word pong.", {agent: "explore", handle: true});
print(h.handle);
print(await wait([h]));
print((await handle(h).control.status()).phase);
const pool = await workpool({subagent_type: "explore", prompt: "For each item, yield its input reversed."}, "rev");
await pool.push([{key: "a", input: "abc"}]); await pool.close();
print(await wait([pool]));
```

Pass: first line `agent://<id>`, then a one-element array whose string contains `pong`, then
`succeeded`, then a keyed aggregate containing key `a`. Before the fix the cell fails with
`Missing required parameter: task` (foreground) or `eval handle unavailable: no registered host`.

---

## 3. A5 (compatibility half) — legacy tool names and arguments

### 3.1 Principle and decision

- **Arguments** the skills, eval kernel, `dag-library` scripts and users' muscle memory use are
  accepted as aliases. They cost nothing in the prompt (not added to schemas), keep old prompts
  working and are invisible otherwise.
- **Tool names** that no longer exist are **not** re-registered as alias tools: every extra tool
  definition is paid for in every session's prompt, and two of the old names collide with the
  current meaning (`task_list` now lists delegated tasks). The shipped skills are rewritten to
  the current tool names instead (§3.6).

Alias resolution rule (all aliases below): if only the alias is present, it is used as the
canonical argument. If both are present with **equal** values, fine. If both are present with
**different** values, the call fails before spawning with a message naming both argument names.
Aliases are not added to the JSON schema; the tool description stays canonical.

### 3.2 `task` tool argument aliases (maho-task `spawn_request` / `run_task_tool`)

Apply at the top level and inside each `tasks[]` item (`crates/maho-task/src/extension.rs:359-526`):

| Old name (interface fact) | Canonical | Behaviour |
| --- | --- | --- |
| `prompt` | `task` | alias |
| `subagent_type` | `agent` | alias |
| `run_in_background` | `background` | alias |
| `load_skills` (array of skill names) | — (new) | accepted; each named skill's `SKILL.md` body is placed before the task text in the child prompt, in the listed order, using the **same lookup roots and missing-skill rule as workflow nodes** (`workflow-dag.md` §3.2, `crates/maho-workflow/src/skills.rs`). Move that resolver into `maho-task` (or `maho-skills`) and let `maho-workflow` call it, so there is one implementation. Empty array = no-op. An unknown skill name does not fail the call: the task runs without it and the result carries one warning per unknown name (owner decision 2026-12-11: `task-integration.md` §9 wins over the earlier "fail the call" wording here). |
| `description` | — (new) | accepted; becomes the record's `description` (shown by `task_list`, `/tasks`) instead of the text derived from the task |
| `task_summary` | — (new) | accepted; same field as `description` when `description` is absent; longer than 80 characters → cut to 80 with an ellipsis |
| `tools`, `apply`, `merge` | — | accepted names; behaviour defined by the A12 spec. Until that lands, they are ignored with a one-line note appended to the tool result naming the ignored arguments (never silently). |

Top-level `agent`/`category`/`model`/`load_skills`/`background` (or their aliases) are inherited
by `tasks[]` items that do not set them (HEAD already inherits `background` and `context`).

### 3.3 `task_output` aliases and modes (maho-task `run_output_tool`)

- `task_id` is an alias of `id`. `id` may be a task id or a task **name** (the record's `name`
  field, latest task with that name in this session).
- `mode` (interface fact; values `status`, `tail`, `full`):
  - absent → current behaviour (status line while active, `<task-result>` when settled; `wait`
    and `timeout_ms` honoured);
  - `status` → never waits; returns the status line (`summary::status_line`) plus, when settled,
    the `<task-result>` envelope;
  - `tail` → never waits; returns the status line, then the last `tail_lines` lines of the
    current run's transcript (`tail_lines`: integer, default 20, clamped to 1..=200; integral
    floats accepted);
  - `full` → never waits unless `wait: true`; returns the whole transcript of the current run,
    capped at 64 KiB by keeping the head and tail with one elision line between them.
  - any other value → error listing the three values.
- Transcript source, first that exists: (1) the child's session file for this task under the
  task state `sessions/` directory (`crates/maho-task/src/record.rs:141`), rendered as plain
  lines: assistant text, one line per tool call naming the tool, one line per tool error;
  (2) the final answer file when settled; (3) the stderr log tail
  (`record.rs:185`). The handle host (§2.3) uses the same source.
- `details` gains `mode` and, for `tail`/`full`, `lines` (number of lines returned).

### 3.4 `team_create` member shape alias (maho-team)

Inline `members[]` items of `team_create` (`crates/maho-team/src/tools.rs:470-483`) also accept
the template member shape that `teams.<name>` already uses (`tools.rs:252-310`): `prompt` as an
alias of `task`, and `kind: "category" | "subagent_type"` with `category` / `subagent_type`
(`subagent_type` → `agent`). An unknown top-level `lead` object is ignored (the calling session is
always the lead in HEAD). Members still need `name`.

### 3.5 Decision per legacy name

| Legacy name used by skills | Decision | Current equivalent |
| --- | --- | --- |
| `task` arg `prompt` | alias (§3.2) | `task` |
| `task` arg `subagent_type` | alias | `agent` |
| `task` arg `run_in_background` | alias | `background` |
| `task` arg `load_skills` | accepted + behaviour (§3.2) | — |
| `task` args `description`, `task_summary` | accepted + behaviour (§3.2) | — |
| `task_output` arg `task_id` | alias (§3.3) | `id` |
| `task_output` arg `mode` (`status`/`tail`/`full`) | implemented (§3.3) | — |
| `team_create` member `prompt`/`kind`/`subagent_type`, `lead` | alias / ignored (§3.4) | `task`, `agent` |
| `team_status` | skill rewrite | `team_members` with `team` |
| `team_list` | skill rewrite | `team_members` without `team` |
| `team_delete` (`team_run_id`, `force`) | skill rewrite | `team_stop` with `team` (no member) |
| `team_run_id` / `teamRunId` | skill rewrite | the team name returned by `team_create`; `task_send` target `<team>/<member>` |
| `team_send_message` (`to`, `summary`, `body`) | skill rewrite | `team_message` (`team`, `member`, `message`) or `task_send` to `<team>/<member>` |
| `team_shutdown_request`, `team_approve_shutdown` | skill rewrite | `team_stop` (per member or whole team) |
| board `task_create` / `task_list` / `task_get` / `task_update` | skill rewrite | `team_task_create` / `team_task_list` / `team_task_get` / `team_task_update` |
| `background_output` (`task_id`) | skill rewrite | `task_output` (`id`) |
| `task_status` | skill rewrite | `task_list`, or `task_output` with `mode: "status"` |
| `subagent_type: "oracle"` | skill rewrite | `category: "ultrabrain"` (read-only consult stated in the prompt) |
| `subagent_type: "reviewer"` | skill rewrite | `category: "unspecified-high"` with the read-only instruction kept in the prompt (see Open question 3) |
| `subagent_type: "plan"` | skill rewrite | `subagent_type: "plan-consultant"` |
| team lead `subagent_type: "sisyphus"` | skill rewrite (drop the `lead` block) | the calling session |

### 3.6 Skill files that must change (all under `assets/omo-latest/skills/`)

Line numbers are HEAD; each edit replaces only the tool name / argument named, keeping the
surrounding instruction.

| File:line | Change |
| --- | --- |
| `adversarial-plan/SKILL.md:17` | preflight requires `team_create`, `task_send`, `team_stop` (instead of `team_delete`) |
| `adversarial-plan/SKILL.md:81` | save the team **name** returned by `team_create`; later `task_send` targets `<team>/<member>` and `team_stop` takes `team` |
| `adversarial-plan/SKILL.md:88` | `team_status` → `team_members` |
| `adversarial-plan/SKILL.md:217` | `team_delete({team_run_id, force})` → `team_stop({team})` |
| `adversarial-plan/tests/static-check.mjs:12,23` | update the two regexes to the new preflight sentence and the `team_stop` cleanup; check 19 keeps passing (aliases stay valid) |
| `ulw-loop/SKILL.md:69` | team lanes: `team_create`, `team_members`, `team_stop`; shared board on `team_task_create` / `team_task_list` / `team_task_update` |
| `ulw-research/SKILL.md:52` | `team_status` → `team_members` |
| `refactor/SKILL.md:190-191` | `background_output(task_id=…)` → `task_output(id=…)` |
| `refactor/SKILL.md:346` | `subagent_type="plan"` → `subagent_type="plan-consultant"` |
| `refactor/SKILL.md:660,742` | `team_list` → `team_members` |
| `refactor/SKILL.md:668-679` | drop the `lead` block; members keep `name` + `prompt` (+ `kind`/`category`), valid by §3.4 |
| `refactor/SKILL.md:696,704,730` | `team_send_message(teamRunId, to, summary, body)` → `team_message(team, member, message)` |
| `refactor/SKILL.md:716` | `team_status` → `team_members` |
| `refactor/SKILL.md:740-741` | shutdown request/approve + `team_delete` → `team_stop` (whole team) |
| `debugging/references/methodology/02-investigate.md:74` | drop the `lead` block |
| `debugging/references/methodology/02-investigate.md:106` | disband with `team_stop` |
| `debugging/references/methodology/04-oracle-triple.md:40,54,70` and `partial-runtime-evidence.md:161` | `subagent_type="oracle"` → `category="ultrabrain"` |
| `remove-ai-slops/SKILL.md:173` | `background_output(task_id=...)` → `task_output(id=...)` |
| `init-deep/SKILL.md:292` | "wait with `task_status`" → wait for completion notifications; `task_list` to check |
| `review-work/SKILL.md:160`, `visual-qa/SKILL.md:303,357,491` | `subagent_type="reviewer"` → `category="unspecified-high"` (keep the read-only wording) — pending Open question 3 |
| `ulw-plan/SKILL.md:98` | replace the admission sentence with the rule actually enforced (§4.4) |

Not changed (already valid after §3.2–§3.4): every `task(... subagent_type=…, load_skills=…,
run_in_background=…)` call, `task_output({mode:"tail"})` (`ulw-execute/SKILL.md:120`,
`ulw-loop/SKILL.md:65`), `team_task_create`/`team_task_update` uses, `dag-library` scripts
(workflow nodes use `subagent_type` natively), `CLEANROOM.md` files (historical records).
Add a `PROVENANCE`/changelog line where the skill directory keeps one (`assets/omo-latest/PROVENANCE.md`).

### 3.7 Tests (new)

1. Given `task` with `{"prompt":"x","subagent_type":"scout","run_in_background":true}`, when
   called, then a background task with agent `scout` and task text `x` is started.
2. Given `{"task":"a","prompt":"b"}`, then the call fails naming `task` and `prompt`, and no task
   is started.
3. Given a skill `demo` under `<cwd>/.omo/skills/demo/SKILL.md` in a trusted project and `load_skills:["demo"]`, then
   the child's prompt file starts with that skill body followed by the task text; in an untrusted project the project root is not searched, so `demo` counts as missing (project trust gating, 2026-12-11); with
   `load_skills:["missing"]` the task still runs and the result warns about `missing` (owner decision 2026-12-11, see §3.2).
4. Given `task_summary` of 120 characters and no `description`, then the record description is 80
   characters ending in an ellipsis.
5. Given a running task with a 30-line transcript, `task_output {"task_id":T,"mode":"tail","tail_lines":5}`
   returns at once with the status line and 5 transcript lines; `mode:"bogus"` errors listing
   `status, tail, full`.
6. Given `team_create` with `members:[{"name":"a","prompt":"p","kind":"subagent_type","subagent_type":"scout"}]`
   and a `lead` object, then member `a` runs agent `scout` with task `p`.
7. Static check over `assets/omo-latest/skills/**`: none of `team_status`, `team_list`,
   `team_delete`, `team_send_message`, `team_shutdown_request`, `team_approve_shutdown`,
   `background_output`, `task_status`, `subagent_type="oracle"`, `subagent_type="plan"` appears
   outside `CLEANROOM.md` files. Put it next to the existing skill tests of the asset tree.

### 3.8 Real-surface check

Start `mhc` in a scratch repo and type `/skill:adversarial-plan plan a tiny README change`.
Pass: the skill passes its tools-present preflight (it no longer stops asking for `team_delete`)
and creates a team visible with `/team`. Then `/skill:init-deep` on a small repo runs its
`explore` scanners without "Unknown agent" or "Unknown category" errors.

---

## 4. A6 / D7 — built-in subagent types

### 4.1 Common contract

- Shipped as bundled markdown agents next to `task.md`/`scout.md` in
  `crates/maho-task/src/agents/` and listed in `BUNDLED` (`crates/maho-task/src/agents.rs:53`).
  Names are interface facts: `explore`, `librarian`, `plan-consultant`, `plan-reviewer`.
- Discovery precedence is unchanged (`agents.rs:331`): project `.omo/agents` (only in a trusted
  project; project trust gating, 2026-12-11), then `<agent dir>/agents`, then bundled; the `agents.<name>` config section applies on top
  (`apply_config`, `agents.rs:227`): `disable: true` removes one, `models`/`reasoning`/`tools`/
  `prompt`/`prompt_append` override as today.
- New neutral frontmatter field `lane: <lane id>` (§5.2) selects the default model chain; it is
  used only when neither the call (`model`, `category`) nor config (`agents.<name>.models`)
  chooses a model. Resolution goes through `resolve_delegate_model` with the lane's rungs as
  `chain` and the parent session model as `system_default` (`model-selection.md` §5.3 steps 5–6),
  so an unavailable lane falls back to the parent model, never to an error. The credential
  re-routing plan (`FallbackPlan`, `crates/maho-task/src/models.rs:46-60`) lists the lane's
  `provider/model` candidates in rung order.
- New neutral frontmatter field `resumable: false`: `task_resume` and a `task_send` that would
  start a continuation run of a **settled** task of such an agent are refused with a message
  telling the caller to start a fresh task instead. Live-run steering is still allowed.
- Explicit `model` in the call still wins for every agent (HEAD rule; see §6).
- All four are read-only: their tool allowlists contain no edit, write, patch, eval, task or
  team tools. `read-only: true` is set so the task tool description marks them.
- Tool names in allowlists are interface facts of other crates; an allowlisted tool that is not
  registered in the child is simply absent (the child must start normally).

### 4.2 Per-agent contract

Prompts are written fresh by the implementer; only the required facts below are mandated.

**`explore`** — fast read-only search of the *local* codebase.
- Tools: `read`, `grep`, `find`, `ls`, `lsp_diagnostics`, `lsp_goto_definition`,
  `lsp_find_references`, `lsp_symbols`, `ast_grep_search`.
- Lane `fast`, reasoning `low`. `background` false. `resumable` true.
- Prompt facts: its scope is the current repository; it changes nothing; each finding names a
  file and line range with a one-line reason; a negative answer is given only after more than
  one kind of search (for example text search and symbol lookup) came up empty.
- Description (tool listing): one sentence saying it is a quick, read-only helper that locates
  code in this repository and explains how a piece of it works.

**`librarian`** — read-only research *outside* the repository: library docs, public source code,
release notes, web.
- Tools: `read`, `grep`, `find`, `ls`, `bash`, `web_search`, `webfetch`, `x_search`,
  `mcp_context7_resolve-library-id`, `mcp_context7_query-docs`, `mcp_grep_app_searchGitHub`
  (MCP names follow `mcp_<server>_<tool>`, `mcp.md`; the builtin servers are `context7` and
  `grep_app`).
- Lane `fast`, reasoning `low`. `background` false.
- Prompt facts: today's date, filled in when the child is spawned; every answer gives a source
  link (URL or `repo/path:line`) for what it states; project-owned documentation and code rank
  above third-party write-ups; `bash` may only run commands that change nothing, plus cloning a
  public repository into a temporary directory outside the workspace; nothing is written inside
  the workspace; when the search came up short, the answer says so.
- Description: research agent for external libraries, APIs and public code, with citations.

**`plan-consultant`** — pre-planning gap analysis of a request or draft plan.
- Tools: `read`, `grep`, `find`, `ls`, `lsp_diagnostics`, `lsp_goto_definition`,
  `lsp_find_references`, `lsp_symbols`, `ast_grep_search`.
- Lane `heavy`, reasoning `xhigh`. `background` false.
- Prompt facts: it neither writes the plan nor changes code; it reads the request or draft and
  the code it touches, then returns findings, each with a suggested default: points the request
  leaves open, how completion would be judged if that is not stated, limits the work must respect,
  assumptions that could turn out wrong, and decisions only the owner can make.
- Description: advisor run before planning that lists open points and missing information in a
  request.

**`plan-reviewer`** — one-shot review of a written plan file.
- Tools: same as `plan-consultant`.
- Lane `deep-heavy` (a different model family from `plan-consultant` by design, so the review
  is independent), reasoning `xhigh`. `background` false. `resumable: false` (each review round
  is a fresh task, as the skills already instruct).
- Prompt facts: it reads the plan file named in the task and checks what the plan claims about
  the repository against the repository itself; it decides whether the plan can be carried out
  as written; the reply's first line is exactly `OKAY` or `REJECT` (interface fact: the planning
  skills gate on `OKAY`); a `REJECT` names each problem that stops execution, where it is and
  what would resolve it; matters of taste are not grounds for `REJECT`.
- Description: reviewer that answers `OKAY` or `REJECT` for one plan file.

### 4.3 Where it plugs in

`crates/maho-task/src/agents/{explore,librarian,plan-consultant,plan-reviewer}.md`; frontmatter
parsing for `lane` and `resumable` in `agent_from_fields` (`agents.rs:142`) and `AgentDefinition`;
lane resolution in `choose_model` (`crates/maho-task/src/models.rs:191`) in the "agent models"
branch; `resumable` checks in `TaskManager::resume` and the continuation path of
`control::send`. `workflow` nodes, `workpool` agents and team members reach these agents through
`TaskScope::request` (`extension.rs:155-165`), so they need no separate change.

### 4.4 Admission rule for the planning agents

The old engine admitted `plan-consultant`/`plan-reviewer` only after a specific skill had been
invoked in the session and a plan artifact had been touched. Recommendation: **do not restore that
skill-state gate** (§6); enforce only a target rule that needs no session bookkeeping:
the task text of a `plan-reviewer` spawn must contain a path to a plan file under `.omo/plans/`
(`.md` extension) that exists: an absolute path, or a relative one taken from the task's cwd, which
may run through a project folder below it (`<project>/.omo/plans/<name>.md`); one file named both ways
counts once. When no such path is present, or more than one distinct such path is present so the
target is unclear, the spawn fails with a message asking for a single plan path. `plan-consultant`
has no admission rule. Update `ulw-plan/SKILL.md:98` accordingly.

### 4.5 Tests (new)

1. `bundled_agents()` names are `task, scout, explore, librarian, plan-consultant, plan-reviewer`;
   all four new ones are `read_only`, have a `lane`, and have tool allowlists containing none of
   `edit`, `write`, `apply_patch`, `eval`, `task`.
2. Given available models containing one model of the `fast` lane and parent `p/main`, when
   `task {agent:"explore", task:"x"}` runs, then the record model is that lane model and the
   model source is `agent`; given no lane model available, then the model is `p/main`, source
   `parent`.
3. Given `agents.explore.models: ["x/y"]` in config, the record model is `x/y`; given
   `agents.librarian.disable: true`, `subagent_type:"librarian"` fails with "Unknown agent"
   listing the remaining agents.
4. Given a project `.omo/agents/explore.md`, it shadows the bundled one in a trusted project; in an
   untrusted project it is ignored and the bundled `explore` runs.
5. Given `plan-reviewer` with a task naming `.omo/plans/release-notes.md` that exists → spawns; naming none or
   two → fails before spawning.
6. Given a completed `plan-reviewer` task, `task_resume` is refused; given a completed `explore`
   task, it is accepted.
7. Given the child run spec for `explore`, the `--tools` argument equals its allowlist
   (`crates/maho-task/src/runner.rs:158-161`).

### 4.6 Real-surface check

In `mhc`, ask: "Use the task tool with subagent_type explore to find where the task tool is
registered." Pass: the task row in `/tasks` shows `agent=explore` and a model from the fast lane
(or the parent model when none is configured), and the result cites
`crates/maho-task/src/extension.rs`. Before the fix: `Unknown agent "explore"`.

---

## 5. A6 — built-in categories with default fallback

### 5.1 The ten built-in categories

Names are interface facts. Descriptions and prompt appends are written fresh; only the facts
below are mandated. "Lane" and "reasoning" are this spec's own default composition.

| Name | Meant for (description facts) | Lane | Reasoning | Prompt-append facts |
| --- | --- | --- | --- | --- |
| `quick` | chores a fast model can finish in a few steps because the change is already clear (a rename, a version bump, a git operation) | `fast` | `low` | make the requested change and nothing around it; list the files touched |
| `unspecified-low` | general work with no better-matching category, where a mid-tier model is enough | `standard` | `medium` | none required |
| `unspecified-high` | general work with no better-matching category that spans several files or needs a careful check (reviews, QA passes) | `heavy` | `high` | check the result before reporting |
| `deep-low` | longer self-directed work: the child investigates, implements and checks a change on its own | `deep` | `medium` | finish without coming back with questions; report what was chosen and what supports it |
| `deep-high` | self-directed work like `deep-low` where the problem is open-ended and a stronger model is worth the cost | `deep-heavy` | `high` | as `deep-low`, and name the options that were considered and dropped |
| `ultrabrain` | problems that need the strongest reasoning model: algorithms, subtle bugs, trade-off analysis, second opinions | `deep-heavy` | `xhigh` | reason the problem through before touching files; a short, argued answer beats wide edits |
| `architect` | system and API design, module boundaries, migration plans | `heavy` | `xhigh` | produce the design and its trade-offs; edit code only when asked |
| `visual-engineering` | user-interface work whose result is judged by how it looks and moves | `standard` | `medium` | look at the rendered result (screenshot or browser) before reporting |
| `artistry` | problems where the obvious approach is not wanted and several different ideas should be tried | `heavy` | `high` | try at least two directions before settling on one |
| `writing` | text deliverables: READMEs, guides, release notes, commit and PR messages | `standard` | `low` | plain, concise language; no filler sections |

No built-in category disables tools.

### 5.2 Lanes (default model chains)

A lane is an ordered list of rungs `{providers (ranked), model, reasoning?}`
(`maho_model_select::ChainRung`, `crates/maho-model-select/src/delegate.rs:10`). Built-in lanes
are produced in `crates/maho-model-select/src/profile.rs`, next to `build_builtin_profiles`
(`profile.rs:182`), with the existing `recommended_rung` helper (`profile.rs:58`) so provider
rankings come from the MIT list in `maho-ext-recommended-models`
(`crates/builtins/maho-ext-recommended-models/src/lib.rs:27,56`). Lanes are delegation data only;
they are **not** model profiles and do not appear in `model_profile` choices.

| Lane | Rungs |
| --- | --- |
| `standard` | the rungs of built-in profile `daily-normal` |
| `heavy` | the rungs of built-in profile `daily-heavy` (launch gating applies as for the profile) |
| `deep` | the rungs of built-in profile `geeky-normal` |
| `deep-heavy` | the rungs of built-in profile `geeky-heavy` |
| `fast` | a new short list of small, fast models: `claude-haiku-5-5` (Anthropic-family providers), then `gpt-6-luna` (GPT-family providers) |

`fast` needs provider rankings for its models: extend `ranked_providers` with those two ids and
add a separate `RECOMMENDED_FAST_MODELS` list. Do **not** add them to
`RECOMMENDED_DEFAULT_MODELS` — that list drives main-session recommendations and auto-switching.
Exact `fast` model ids are an owner decision (Open question 1).

Lane rung reasoning is replaced by the category's (or agent's) reasoning from §5.1/§4.2 unless
the user configured one.

### 5.3 Merge with user configuration and fallback (maho-task `models.rs`)

For a category name `C` requested by `category` (task item, workflow node, workpool agent, team
member):

1. User entry `categories.C` with `disable: true` → `C` does not exist (built-in included).
2. User entry exists → it is the user definition `U`; the built-in `B` (if `C` is built-in)
   still supplies everything `U` leaves out: description, prompt append, reasoning, and the lane
   as `chain`. Field precedence per `model-selection.md` §5.4: `U.models`/`U.model` →
   `user_model`, `U.fallback_models` → `user_fallbacks`, `B`'s lane → `chain`. A user
   `prompt_append` replaces the built-in one; user `tools` apply as today.
3. No user entry, `C` built-in → `B` alone: `chain` = its lane, reasoning from §5.1.
4. Neither → error "Unknown category". The message lists all available categories (built-in and
   configured, sorted), replacing the "no categories are configured" text at
   `crates/maho-task/src/models.rs:218`.
5. Fallback when nothing in the chain is available, or the model cache is cold: the parent
   session's model (`system_default`), model source `parent` — never an error, and never a
   silent different category. (The one-time "category unavailable" notice is defect A16, not
   this spec.)

The model source string keeps the HEAD format: `category:<name>`, with ` (fallback)` when a
fallback candidate or later rung was chosen.

`category_names` / `category_description` (`models.rs:108-130`) return built-ins plus user
entries (minus disabled), so the `task` tool description (`extension.rs:577-606`) lists the
built-in categories with their descriptions. A user entry for an unknown name keeps working
exactly as today.

### 5.4 Agent + category together

HEAD allows `agent` and `category` in one call (category picks model and appends its prompt,
agent picks base prompt and tools). Keep it. Without `agent`, the default agent `task` runs the
category.

### 5.5 Coverage through the other entry points

`workflow` nodes (`category`), `workpool` agents (`agent.category`), and team members
(`category`, and template `kind: "category"`) all call `TaskScope::request`
(`crates/maho-task/src/extension.rs:155`), so built-in categories and agents work there with no
change in those crates; tests below prove it.

### 5.6 maho-config

No new keys. `categories.<name>` and `agents.<name>` already accept every field used here
(`config-keys.md` "categories"). Built-in category and lane data deliberately live in
`maho-task` / `maho-model-select`, not in the config view: the view stays "what the user wrote",
so `mhc config` output and the writer never materialise built-ins into user files. The `lane`
and `resumable` frontmatter fields are agent-file fields, not `omo.jsonc` keys.

### 5.7 Tests (new)

1. Given an empty config view and available `[<a fast-lane provider/model>]`, parent `p/main`,
   `task {category:"quick", task:"x"}` → model is the fast-lane model, thinking `low`, source
   `category:quick`.
2. Same with available empty → model `p/main`, source `parent`, no error.
3. Given `categories.quick.models: ["u/m"]` → model `u/m`; given additionally `prompt_append:
   "P"` → the child prompt ends with `P` and not the built-in append.
4. Given `categories.writing.disable: true` → `category:"writing"` fails "Unknown category"
   and the message lists the other nine built-ins.
5. `category_names(Some(&json!({})))` returns the ten built-in names; with `categories.mine` it
   returns eleven.
6. `category:"nope"` with no config → error naming `nope` and listing the ten built-ins.
7. A workflow with one node `{category:"quick"}`, a workpool with `agent.category:"deep-low"`
   and a team member `{category:"unspecified-high"}` each start a task whose record
   `model_source` begins with `category:` (fake runner).
8. Lane data: the `standard`/`heavy`/`deep`/`deep-heavy` lanes equal the rungs of the matching
   built-in profiles; `RECOMMENDED_DEFAULT_MODELS` is unchanged by the `fast` lane.

### 5.8 Real-surface check

With no `categories` key in `~/.omo/omo.jsonc` or the project `.omo/omo.jsonc`, run one js eval
cell in `mhc`: `print(await tool.task({task: "Reply with ok.", category: "quick"}))`, then
`/tasks`. Pass: the cell prints a `<task-result>` with `ok`, and the `/tasks` row shows a model
(fast-lane model or the parent model). Before the fix: `Unknown category "quick": no categories
are configured`.

---

## 6. Not restored as they were (with recommendation)

| Old behaviour | Recommendation | Reason |
| --- | --- | --- |
| Alias **tools** `team_status`, `team_list`, `team_delete`, board `task_create`/`task_get`/`task_update`, `team_send_message`, shutdown tools | Not registered; skills rewritten (§3.5–§3.6) | each alias tool costs prompt tokens in every session; `task_list` collides with its current meaning; argument aliases cover the cheap cases |
| `explicit model` refused for built-in agents and for categories | Not restored; explicit `model` wins (HEAD rule) | refusing a user's explicit choice is surprising; config overrides remain the normal route |
| `category` and `subagent_type` mutually exclusive | Not restored; combination allowed (§5.4) | strictly more capable; skills that use one of them are unaffected |
| Planning-agent admission based on recorded skill invocations and plan-artifact references | Replaced by the plan-path rule (§4.4) | needs per-session skill-invocation bookkeeping that no MIT crate has; the skill text already instructs the order; the plan-path rule keeps the useful guarantee (a reviewer always has a concrete plan) |
| Reviewer-name canonicalisation (old internal reviewer agent names mapped to newer ones) and the reviewer-agent set used by the maximum-orchestration mode | Out of scope here | belongs to the ultrawork specs (`ultrawork*.md`) if they need named reviewers |
| Per-model switching of a category's prompt append (different append for newer GPT models) | Not restored | model-specific prompt tuning is brittle; one append per category |
| Category "gate" models (a built-in category hidden unless a specific model family is reachable) | Not restored; fallback to parent instead (§5.3 step 5) | hiding categories makes skills fail with "Unknown category"; a visible category that runs on the parent model is the safer default; A16/A17 report unavailability |
| Old model chains per agent/category (specific provider lists and model ids) | Replaced by lanes built from the MIT recommended list (§5.2) | single source of truth with the model profiles; no copied data |

---

## Leak self-check

- [x] No fenced code block is Rust/TypeScript/JS from the SUL tree. The only fenced block (§2.6)
      is a user-typed eval cell using the public kernel API documented in MIT
      `eval-prompt-template.txt` / `eval-virtual-schemas.json`.
- [x] No sentence translates or paraphrases a SUL comment, doc comment or prompt (see the leak
      review below for the passages corrected after review). Agent and
      category descriptions and prompt facts were written from the role names, the shipped
      skills' expectations (`OKAY`/`REJECT`, one-shot reviewer, explore/librarian split) and
      the MIT agent format; old prompt and description texts were not reused.
- [x] No table mirrors a SUL constant table row-for-row. Category/agent **names**, tool names,
      argument names, `mode` values and error codes are marked interface facts. Lanes,
      reasoning levels and model choices are this spec's own composition from MIT data
      (`maho-model-select` built-in profiles, `maho-ext-recommended-models`); they differ
      from the old chains.
- [x] New identifiers are neutral: `lane`, `resumable`, lane ids `fast`/`standard`/`heavy`/
      `deep`/`deep-heavy`, `RECOMMENDED_FAST_MODELS`, codes `eval_handle_lost`,
      `eval_agent_failed`, `eval_handle_cancelled`. OmO persona names appear only where the
      shipped skills or users depend on them (agent names `plan-consultant`, `plan-reviewer`
      are themselves neutral; the skill words to be removed — `oracle`, `sisyphus` — are only
      named as text to delete).
- [x] OmO-original features specified here are the owner-approved exception (built-in agents,
      categories, compatibility names); the maximum-orchestration mode, persona prompt set and
      plan-continuation state format are not specified.

## Open questions

1. `fast` lane model ids: this spec proposes `claude-haiku-5-5` then `gpt-6-luna` (both present
   in the `maho-ai` catalog). Confirm or name others (a Google flash model could be a third rung
   once `maho-ext-recommended-models` ranks Google providers).
2. Lane composition for `visual-engineering` and `writing` uses `standard` (no Google model is in
   the MIT recommended list). Should a Google-family rung be added to the recommended list for
   these two?
3. `subagent_type: "reviewer"` in `review-work`/`visual-qa`: rewrite to
   `category: "unspecified-high"` (this spec's recommendation), or ship a fifth bundled
   read-only `reviewer` agent? The skills currently tell users to configure their own.
4. Should `plan-consultant` and `plan-reviewer` default to `background: true`? They are long
   runs and the skills always start them in the background; this spec keeps `false` so a bare
   call behaves like every other agent.
5. `librarian` gets `bash` for cloning public repositories; acceptable, or keep it strictly
   tool-only (web/MCP) and drop `bash`?

## Leak review (2026-12-10)

Reviewer: clean-room spec reviewer (separate session from the writer). Compared against
`crates/omo/senpi-task/src/agents/builtin/{mod.rs,prompts.rs}`,
`crates/omo/senpi-task/src/category/{builtins.rs,prompts.rs}` and the old task tool sources in the
pre-removal tree. Owner exception applied: built-in agent/category names, tool names, argument
names, `OKAY`/`REJECT` and error codes are interface facts.

| Checklist item | Result |
| --- | --- |
| No fenced code block from the SUL tree | pass (the §2.6 block is a user-typed eval cell against the MIT kernel API) |
| No translation/paraphrase of SUL comments, doc comments or prompts | **fixed**: (1) §4.2 `explore` prompt facts and description tracked the old explore prompt/description ("where is X" questions, launch searches in parallel, find all matches not just the first); rewritten. (2) `librarian` facts mirrored the old prompt's source-preference and coverage-labelling lines; rewritten. (3) `plan-consultant` facts and description mirrored the old pre-planning consultant description ("hidden intentions, ambiguities") and its output sections; rewritten as neutral findings. (4) `plan-reviewer` facts mirrored the old reviewer prompt's checklist (reference verification, executability, QA scenario check, blockers only, no style nits); rewritten to the required facts only. (5) §4.4 plan-path rule restated the old reviewer prompt's input-validation wording ("exactly one ... 0 or 2+"); reworded (same behaviour). (6) §5.1 category descriptions for `quick`, `unspecified-low`, `unspecified-high`, `deep-low`, `deep-high`, `ultrabrain`, `visual-engineering`, `artistry`, `writing` were close paraphrases of the old category descriptions (for example "tasks that don't fit other categories, low/high effort", "one goal, one deliverable", "central decision ... settled from evidence"); the description column and the matching prompt-append facts were rewritten. |
| No SUL constant table mirrored row-for-row unless marked | pass (the category table keeps the ten names, which are interface facts; lanes and reasoning levels are composed from MIT `maho-model-select` data and differ from the old per-category chains; the old chains are not reproduced) |
| No SUL test vectors reused as test values | **fixed**: §4.5 test 5 used the plan path `.omo/plans/a.md`, which is a fixture value of the old skill-invocation tracker and plan-state tests; replaced with `.omo/plans/release-notes.md`. Other test literals were grepped against the old tests; the remaining overlaps are interface names (category/agent names, model ids from the MIT catalog). |
| No proposed identifier is an OmO-internal name | pass (`lane`, `resumable`, `RECOMMENDED_FAST_MODELS`, `eval_handle_lost`, `eval_agent_failed`, `eval_handle_cancelled`; none exists in the SUL tree as a type/fn/module name; `run_in_background` and `team_run_id` appear only as legacy argument names) |
| OmO-original features | present by owner exception only (built-in agents and categories, legacy names) |

Changes made: §4.2 prompt facts and descriptions of all four agents, §4.4 wording, §5.1
description and prompt-append columns, §4.5 test 5 plan path; one clarifying clause in the writer's self-check.
