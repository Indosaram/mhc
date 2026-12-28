# Delegated work integration: status, cost, wake sources, delivery, renderers, RPC

Clean-room behaviour spec for the integrations around the MIT delegation crates (`maho-task`,
`maho-workflow`, `maho-team`, `maho-workpool`) that were lost when `crates/omo/**` was removed
(commit 973103fe7). The tools themselves work (`task.md`, `task-control.md`, `team.md`,
`workflow-dag.md`, `workpool.md`); what is missing is everything that connects them to the
footer, the side panel, the session lifecycle, other extensions, the transcript renderer and
external RPC clients.

Repository-owner exception to README rules 3/4: every item below is specified even where the
original feature was OmO-original. Externally visible names that users' configs, skills, scripts
or other extensions in this tree depend on are kept verbatim and are marked **interface fact**.
Internal identifiers proposed here are neutral; the implementer may rename them as long as they
stay neutral.

All `file:line` references are to the current MIT tree (`/home/projects/mhc-wt/omo-regressions`,
HEAD of the branch this spec was written on).

| Defect id | Section |
| --- | --- |
| A1 | §1 Footer status `omo-task` / `omo-dag` |
| A2 | §2 Subagent spend, turns, tool calls and activity |
| A3 | §3 Wake sources `senpi-task` / `omo-dag` |
| A7 | §4 Steer vs follow-up delivery |
| A8 | §5 Delivery of tasks that settled while the parent was closed |
| A9 | §6 Pause on session hold |
| A10 | §7 Message renderers, tool renderers and live progress |
| A11 | §8 Foreground-to-background promotion on the prompt-cache wait budget |
| A12 | §9 Extra `task` parameters |
| A13 | §10 Fast-tier inheritance |
| A14 | §11 Marking delegated children for the keyword engine |
| A15 | §12 `/tasks --all` and detailed rows |
| A16 | §13 Category-unavailable warning |
| A18 | §14 Once-per-session usage guidance |
| A19 | §15 Disable switch |
| A20 | §16 `task.*` keys and `exclude_models` |
| A21 | §17 `omo.task.*`, `omo.dag.*`, `omo.modelRouting.resolve` RPC |
| A22 | §18 Stale comments and docs |

Not covered here (owned by other specs of the same set): A4 (eval bridges), A5 (skill/tool
names), A6 (built-in agents and categories), A17 (doctor category check, see D-items).

Shared vocabulary used below:

- **Counted task**: a `maho-task` record of the current session (`owner_session` = this session)
  that is shown as one unit of background work. §1.2 defines which records count.
- **Active**: record status `queued` or `running` (`TaskStatus::is_active`,
  `crates/maho-task/src/record.rs:31`), or held by §6.
- **Settled**: any other status.
- **Run** (workflow): a `maho-workflow` run (`WorkflowRun`, `crates/maho-workflow/src/state.rs:200`);
  active while `RunStatus` is `pending`, `running` or `paused`.

---

## 1. Footer status `omo-task` / `omo-dag` (A1)

### 1.1 What the user sees

While delegated work runs, the TUI footer shows one activity group, for example
`⠋ 2 tasks running · 4/9 done`, `tasks 9/9 done · 1 failed`, `3 queued`, `1 paused`. The
rendering already exists and is not to be changed:

- consumer: `crates/maho-interactive/src/components/footer.rs:134-158` (`background_tasks` sums the
  two keys), `:166-198` (`background_task_text` builds the text), `:575-598` (placement, fold
  priority, never folds while it contains ` failed`), `:118-124` (spinner only while ` running`);
- merge: `crates/maho-interactive/src/interactive_ui_host.rs:32-49` folds every status key among
  `omo-task`/`omo-dag` whose value parses as `BackgroundTaskStatus` into a single `omo-task` text
  and removes the folded keys. A value that does not parse is shown as plain text under its own
  key (so `omo-dag` may also carry a plain label such as `dag tracking 2 runs`).

Nothing in the tree produces these keys today. This section specifies the producers.

### 1.2 Interface facts

- Status keys: `omo-task` (produced by `maho-task`) and `omo-dag` (produced by `maho-workflow`).
- Value: JSON serialization of `maho_ext_api::BackgroundTaskStatus`
  (`crates/maho-ext-api/src/types.rs:1093-1111`): object with integer fields `running`,
  `completed`, `total`, `queued`, `paused`, `failed`. Clearing = `set_status(key, None)`.
- Publish through `ExtensionUi::set_status` of the session's context UI.

### 1.3 Which records are counted

`omo-task` counts records of this session's task manager that are:

1. `background == true` (foreground tasks are already visible as the running tool call, §7), and
2. not workflow nodes. Workflow nodes are counted by `omo-dag` instead, so a node is never
   counted twice. Today a node is a quiet task with `group = <run id>`
   (`crates/maho-workflow/src/addon.rs:103-104`); add an explicit owner-kind marker to
   `SpawnRequest`/`TaskRecord` (neutral name, values `workflow`, `workpool`, `team`, absent for a
   plain task) so the filter does not guess from `group`. Team members and workpool workers are
   counted as tasks.

`omo-dag` counts runs of this session (`WorkflowScheduler::list(parent_session)`,
`crates/maho-workflow/src/scheduler.rs:284`), one unit per **node** of every active run, so the
footer reads "N tasks running" for N running nodes:

| `BackgroundTaskStatus` field | `omo-task` (task records) | `omo-dag` (nodes of active runs) |
| --- | --- | --- |
| `running` | status `running`, not held | node `scheduled` or `running` |
| `queued` | status `queued`, not held | node `pending` or `blocked` |
| `paused` | active and held by §6 | node `paused` |
| `completed` | status `completed` | node `completed` or `skipped` |
| `failed` | status `failed` or `interrupted` | node `failed` |
| `total` | all counted records in the window (§1.4), cancelled included | all nodes of the counted runs |

Cancelled records/nodes add to `total` only.

### 1.4 Window and clearing

- The window starts when a counted task (or run) becomes active while no counted unit of that
  producer is active. Starting a window resets all counters to the units started from then on.
- While any counted unit is active, the producer publishes on every change.
- When the last active unit settles, the final tally stays on screen. It is cleared
  (`set_status(key, None)`) when either (a) the tally has `failed == 0`, at the next
  `AgentEnd` of the parent (so the user sees "tasks 3/3 done" until the turn that consumed the
  results ends), or (b) the user submits new input (`EventKind::Input` with a user source) after
  the window settled, whatever the failure count.
- If a value would be identical to the last published one it is not re-published.
- Only interactive (TUI) sessions publish; in print/RPC mode the calls are skipped (the RPC
  equivalent is §17).

### 1.5 Change notification

`maho-task` has no change hook today. Add one in `TaskManager` (neutral name, e.g. a list of
change listeners) fired after every record write that changes `status`, `pid`, or the fields of
§2. The existing `TaskObserver` (`crates/maho-task/src/isolation.rs:33-44`) only sees start and
finish; it may be extended instead. `maho-workflow` already broadcasts `RunEvent`s
(`scheduler.rs:172` `subscribe`); the `omo-dag` producer subscribes there and also re-reads on run
start, pause, resume and terminal transitions.

`TaskAddon` (`crates/maho-task/src/extension.rs:220-236`) gives an addon no access to session
events or the UI. Give addons a registration hook that receives the `ExtensionApi` (or the
session's event subscriptions) so `maho-workflow` can publish `omo-dag` (§1), its wake source (§3)
and its pause handling (§6) from its own crate.

### 1.6 Tests

1. Given two background tasks started in a session with a TUI, when both are running, then the
   last `omo-task` value is `{"running":2,"completed":0,"total":2,"queued":0,"paused":0,"failed":0}`.
2. Given those tasks, when one completes and one fails, then the value has `completed:1`,
   `failed:1`, `running:0`, and it is still present after the next `AgentEnd`; after a user input
   event it is cleared.
3. Given a window that settled with no failure, when the parent's turn ends, then `omo-task` is
   cleared.
4. Given a settled window, when a new background task starts, then `total` is 1 (the window was
   reset).
5. Given a foreground `task` call, then no `omo-task` value is published for it.
6. Given a workflow run with 3 nodes, one running and two pending, then `omo-dag` is
   `{"running":1,"queued":2,"total":3,...}` and the node's task is absent from `omo-task`.
7. Given both producers active, then `InteractiveFooterData::get_extension_statuses` returns a
   single `omo-task` text whose counts are the sums (existing merge; regression test only).
8. Given print mode, then `set_status` is never called with these keys.

**Real-surface check**: run `mhc` in a tmux pane with a faux or cheap model, ask it to start two
background `task`s that each run `sleep 20` through bash; capture the pane and see
`⠋ 2 tasks running · 0/2 done` in the footer, then `tasks 2/2 done` after they finish, gone after
the next turn ends.

---

## 2. Subagent spend, turns, tool calls and activity (A2)

### 2.1 What the user sees

- Footer cost segment `$<parent> +<subagents>` (`footer.rs:353-362`), fed by
  `FooterDataProvider::set_subagent_cost` (`crates/maho-core/src/footer_data_provider.rs:186`)
  through `ExtensionUi::set_subagent_cost` (`crates/maho-ext-api/src/types.rs:2177`,
  `crates/maho-interactive/src/interactive_extension_ui.rs:564`, `interactive_mode.rs:13242`).
  The provider ignores non-finite and negative values; `None` hides the `+` part.
- Side panel task board: per-task activity line and spend, and the "tasks $" total
  (`crates/maho-side-panel/src/tasks.rs:96-107` reads `activity` and `cost` or `cost_usd` from the
  task record JSON; `:186-199` adds a task's cost to the total once, when it settles).

### 2.2 Data to capture per task

Persist on `TaskRecord` (`crates/maho-task/src/record.rs:47-108`), serialized into
`<state>/<id>.json`, all optional and omitted when unknown (**interface facts** for the field
names the side panel already reads: `cost_usd`, `activity`):

| Field | Meaning |
| --- | --- |
| `cost_usd` | Sum of the child's assistant-message costs over **all runs** of this task (resumes included). |
| `turns` | Number of assistant messages of the current run. |
| `tool_calls` | Number of tool calls of the current run. |
| `input_tokens`, `output_tokens` | Totals of the current run. |
| `activity` | One line (at most 80 visible characters) describing what the child does now: the running tool name and a short argument summary, else the last line of the last assistant text; cleared when the task settles. |

Source of truth: the child's own session file in `<state>/sessions/` (the runner passes
`--session-dir` and `--session-id`, `crates/maho-task/src/runner.rs:132-170`). Each assistant
message entry carries a senpi `usage` object with a `cost.total` number; tool calls appear as
`toolCall` content parts. The task-control D7 logic already reads this file. Read it
incrementally (keep the byte offset per run), never re-parse from the start on each change.
Alternative accepted if simpler: switch the child to `--mode json` and parse its event stream on
stdout; then `<id>.md` must still receive the final answer text as today.

Updates while running: on file-system change notification of the session file, or a bounded
refresh no more often than once per 500 ms while a child is running. Write the record and fire
the §1.5 change hook at most once per refresh.

### 2.3 Publishing the subagent cost

- Value: sum of `cost_usd` over every task whose `root_session` equals the current session id
  (this includes grandchildren: a child's own children have the same root), across all state
  directories under `<agent dir>/tasks/` that the tree uses. Live runs contribute their current
  partial cost.
- Publish via `ctx.ui.set_subagent_cost(Some(total))` when `total > 0`, `None` otherwise; only
  when `supports_subagent_cost()` is true; skip when unchanged since the last publish.
- Publish at session start (seeding from records already on disk, so a resumed session shows its
  past spend), and on every change hook.

### 2.4 Tests

1. Given a child session file with two assistant messages costing 0.10 and 0.05, when the task
   settles, then its record has `cost_usd: 0.15`, `turns: 2`, and `activity` absent.
2. Given a resumed task (second run costing 0.02), then `cost_usd` is 0.17 and `turns` counts only
   the second run.
3. Given two tasks of this session costing 0.15 and 0.30 and one of another root costing 9.0, then
   the last `set_subagent_cost` value is `Some(0.45)`.
4. Given no task with cost, then `set_subagent_cost(None)` (or no call at all) and the footer shows
   no `+` segment.
5. Given a running child that just emitted a `bash` tool call, then the record's `activity`
   starts with `bash` and is at most 80 visible characters.
6. Side-panel regression: given the record JSON written by maho-task, `TaskUpdate::from_record`
   yields `cost == Some(0.15)` and a non-empty `activity` while running.
7. Given a session resumed with one settled task costing 0.20 on disk, then the footer shows
   `+0.20` right after start.

**Real-surface check**: in the TUI, delegate one background task to a paid model, wait for it to
finish; the footer cost reads `$x.xx +y.yy` with a non-zero `y.yy`; open the side panel (its
toggle key) and see the task's spend and the tasks total.

---

## 3. Wake sources `senpi-task` / `omo-dag` (A3)

### 3.1 Consumers already in the tree

| Consumer | What it needs |
| --- | --- |
| `crates/maho-core/src/session_activity.rs:28-58` (`WakeSourceTracker`) via `agent_session.rs:18147-18151` | `source`, `activeCount`; `kind: "children"` makes the count a child count; `items` for wait detail |
| `is_session_busy` (`agent_session.rs:15925`) → host idle eviction and teardown | a parent waiting on children must be busy |
| `crates/maho-rpc/src/session_unload.rs:103-107` | child-task sources are recognized by the `senpi-task` prefix |
| `crates/extensions/maho-ext-ferryx-agent-state/src/lib.rs:8-14` | `senpi-task` and `omo-dag` keep the agent "working" |
| `crates/builtins/maho-ext-goal/src/{prompt.rs:129,wait_progress.rs:35-60}` | `senpi-task` waiting label ("N tasks") and stall advice |
| `crates/builtins/maho-ext-hooks/src/stop_lifecycle.rs:203-235` | any non-zero source holds the Stop hook until it drains |
| `crates/builtins/maho-ext-goal/src/runtime.rs:90` | emits `wake_source_state_request` and expects every producer to answer |

### 3.2 Interface facts

- Event channel `wake_source_state` on the extension event bus (`api.events`), payload object:
  `{"source": <name>, "kind": "children", "activeCount": <number>, "items": [<item>...]}`.
- Source names: `senpi-task` (maho-task) and `omo-dag` (maho-workflow).
- Item: `{"id": <string>, "description": <string>, "startedAtMs": <number>}`; the core caps the
  list at 32 (`crates/maho-core/src/lifecycle_wait_items.rs:9`), producers may send all.
- Request channel `wake_source_state_request` (payload ignored): every producer answers with its
  current state on `wake_source_state`, even if unchanged.

### 3.3 Rules

`senpi-task`:

- `activeCount` = number of active records owned by this session that the parent will be woken
  for: background tasks (quiet ones included: team members and workpool workers are still this
  session's children), excluding workflow nodes (they belong to `omo-dag`). Held tasks (§6) stay
  counted.
- `items`: one per counted record; `id` = task id; `description` = name, else the first line of
  the task description; `startedAtMs` = `started_at_ms`.
- Emit on every change of the set of counted ids (compare the ordered id list with the last
  emission; do not emit on unrelated field changes), at session start (also when 0, so a reload
  clears stale state), and an explicit `activeCount: 0` at session shutdown.

`omo-dag`: same rules over active runs of this session: `id` = run id, `description` = run name,
`startedAtMs` = run start (or creation) time. A run the user paused explicitly (`/dag pause`)
stays in the `omo-dag` footer value as `paused` but is not counted here: only the user's resume
restarts it, so it must not keep the parent busy (Stop hook held, ferryx "working") until then.
Runs held by §6 stay counted, like held tasks.
`omo-dag` also publishes `awaitedCount`, the runs a print run (`mhc -p`) stays up for
(`workflow-dag.md` D5), and emits when one of them settles a node. `senpi-task` publishes it too: the
background tasks whose result will wake the parent (none while the session is held), and it emits when
one of them takes a turn.

A drain (`activeCount` becoming 0) must be emitted **after** the completion message that wakes
the parent has been handed to `send_message` (§4), so consumers that wait for a drain never see an
idle gap before the wake turn.

### 3.4 Tests

1. Given a session with one background task running, then the last `wake_source_state` event for
   `senpi-task` has `activeCount: 1`, `kind: "children"` and one item with the task id.
2. Given that task settles, then an event with `activeCount: 0` follows the `task-result`
   `send_message` call (record the order of both on a test bus/sender).
3. Given a `wake_source_state_request` with nothing running, then one `senpi-task` and one
   `omo-dag` event with `activeCount: 0` are emitted.
4. Given a foreground task, then `activeCount` stays 0.
5. Given a running workflow run with a running node, then `omo-dag` has `activeCount: 1` and
   `senpi-task` does not count the node's task.
6. Integration: given an `AgentSession` with the task extension and a running background task,
   then `is_session_busy()` is true; after it settles and the result turn ends, false.
7. Integration with `maho-ext-hooks` StopLifecycle: a Stop is held while `senpi-task` is non-zero
   and dispatched after the drain grace.

**Real-surface check**: under ferryx, start a background task and end the turn; the pane's agent
state stays `working` until the task's result turn finishes. Without ferryx: with a goal active
(`/goal ...`), the footer shows the goal waiting label naming "1 task" while the child runs.

---

## 4. Steer vs follow-up delivery (A7)

### 4.1 Behaviour to restore

When a background task settles while the parent is **mid-turn**, its result reaches the parent
model at the parent's next tool boundary instead of after the whole turn ends. When the parent is
idle, the result starts a turn at once (unchanged).

Mechanism: `DeliverAs::Steer` (`crates/maho-ext-api/src/types.rs:4164-4168`) with
`trigger_turn: true`. Change:

- `deliver_batch` (`crates/maho-task/src/transport/batch.rs:353-377`): `FollowUp` → `Steer`.
- `TaskScope::notifier` (`crates/maho-task/src/extension.rs:170-195`), used by team notices
  (`team-update`, `team.md` §3.5): `FollowUp` → `Steer`. This supersedes the "follow-up delivery"
  wording of `team.md` §3.5; that sentence must be updated in the same change.
- `workflow-update` and `workpool-aggregate` notices keep their current mode (they are not part of
  the reported defect); see Open questions.

Batching (`SettledBatcher`, `crates/maho-task/src/transport/mod.rs:43-105`) is unchanged: several
completions that settle together still arrive as one message.

**Recommendation**: restore. The audit flagged this as possibly deliberate; no clean-room spec
(`task.md` §7 says "follow-up" only to name the message) records a decision to delay results to
the end of the turn, and the old user-facing guidance promised mid-turn delivery, which §14
repeats.

### 4.2 Tests

1. Given a parent turn that is executing a sequence of tool calls, when a background task settles
   between two of them, then the `task-result` message is in the transcript before the parent's
   next assistant message (use the faux provider: the assistant's next request must contain it).
2. Given an idle parent, when a task settles, then a new turn starts with the result as its
   input (regression).
3. Given a team member run settling mid-turn, then the `team-update` message is delivered at the
   next tool boundary.

**Real-surface check**: in the TUI, start a 10-second background task, then ask the model to run
`sleep 3` in bash five times sequentially; the `task-result` card appears between the bash calls
and the model mentions the result before the fifth call.

---

## 5. Tasks that settled while the parent was closed (A8)

### 5.1 Behaviour

Children are spawned with `kill_on_drop(false)` (`runner.rs:210`) so they outlive a parent that
exits. Today their records stay `running` until a lazy reconcile marks them `interrupted`
(`record.rs:388-398`) and their result is never delivered. Restore:

1. **Delivered marker**: add `delivered_at_ms` (optional, ms) to `TaskRecord`. Set it only when the
   host confirms the `task-result` message was durably recorded (use
   `ExtensionApi::send_message_with_receipt`, `types.rs:7124`, and set the field when the receipt
   settles `Ok`). Quiet tasks, foreground tasks, and tasks whose result went back as a tool result
   are marked at settle time (nothing to deliver later).
2. **At `SessionStart`** of a session (startup or resume of the same session id; not a fresh
   session), for every record of this session's state directory with `owner_session` = this
   session:
   - settled, background, not quiet, `delivered_at_ms` absent → deliver (step 4);
   - status `running` and the child process is still that child (existing check
     `is_task_child`, `record.rs:378`) → **re-attach**: watch the process until it exits (a
     bounded periodic liveness check is acceptable here, as `maho-workflow` does for orphans,
     `crates/maho-workflow/src/addon.rs:28` `ORPHAN_CHECK`), then settle the record from the child's session file: last
     assistant message with stop reason `stop` → `completed`, `error`/`aborted` → `failed`, no
     assistant message → `interrupted`; read `<id>.md` as the output; then deliver;
   - status `running` or `queued` and the child is gone → settle from the child's session file the
     same way (instead of the blanket `interrupted`) and deliver.
   Re-attachment is gated by `task.resume_children` (default `true`, §16); when false, such
   records are marked `interrupted` as today and still delivered.
3. Re-attached tasks count in §1 and §3 like live ones.
4. Delivery uses the normal batch path (§4), one batch for everything found at start, with
   `trigger_turn: true`, so the resumed session processes the results.
   A result that a tool call returned is marked once the session has recorded that call's result
   (checked at each turn end); if the parent's run ends without it, the result is sent as a message.
5. Never deliver a record twice: set `delivered_at_ms`; a record with the field set is skipped.
   A background run that settles while a `task_output` call with `wait` is waiting on it is marked
   delivered instead of sent: that call returns the result as its tool result, so a message would
   show the parent the same result twice.

### 5.2 Tests

1. Given a state dir with a `completed` background record without `delivered_at_ms`, when the
   session starts with the same id, then one `task-result` message containing it is sent and the
   record gets `delivered_at_ms`.
2. Given the same record already delivered, then nothing is sent.
3. Given a `running` record whose pid is not alive and whose session file ends with an assistant
   message stopped normally, then the record becomes `completed` and is delivered.
4. Given a `running` record whose process is still alive (spawn a real short-lived child in the
   test and record its pid/start time), then it is re-attached, counted by `senpi-task`, and
   delivered once the process exits (await the delivery event with a bounded timeout; no sleeps).
5. Given `task.resume_children: false`, then that record becomes `interrupted` and is delivered.
6. Given a delivery whose receipt fails, then `delivered_at_ms` stays absent and the next session
   start delivers it.

**Real-surface check**: start a background task that runs ~30 s, quit `mhc` immediately, wait,
then `mhc --resume` (or `/resume` the same session): a `task-result` card for that task appears
and the model reacts to it.

---

## 6. Pause on session hold (A9)

### 6.1 Behaviour

When the user stops the parent session (Escape/stop; the core emits
`ExtensionEvent::SessionHoldChanged { change: "paused", pause_seq, holds }`,
`crates/maho-core/src/agent_session.rs:8702-8723`, event kind at `types.rs:887`), delegated work
of that session must stop making progress the user did not ask for; on `change: "resumed"` it
continues. `maho-workpool` already implements this (`crates/maho-workpool/src/extension.rs:586-608`,
`engine.rs:1219-1245`; `workpool.md` §8) and is the model:

`maho-task`:
- On `paused` with sequence `s`: record the hold for the session (keep the max sequence). Queued
  tasks of the session are not started while held. Running background children keep running (a
  child process cannot be suspended portably) but their results are **not delivered** while held:
  completions are kept queued in the batcher and delivered on release. Other notices to the parent
  (team updates, workflow notices) are kept the same way and sent in order on release. Foreground tasks are
  already cancelled by the stop itself (tool cancellation path, `extension.rs:505-520`).
- On `resumed` with sequence `r >= s`: release; start queued tasks; flush held completions in one
  batch. A resume with an older sequence is ignored.
- Held active tasks count as `paused` in §1.

`maho-workflow`:
- On `paused`: mark each active run of the session as held (a persisted `held` flag, kept apart
  from the explicit `/dag` pause `user_paused`) and set its status `paused`. No node is dispatched
  while held. Nodes already running keep running, as held tasks do (their children cannot be
  suspended portably and killing them would throw away the work); their results are recorded and
  the notices they produce wait for the release like every other notice to the parent.
- On `resumed` (sequence rule as above): clear `held` on the runs it held and continue them; runs
  paused explicitly by the user stay paused. A held run picked up by a new process after its
  owner ended is no longer held (the hold belonged to the ended process) and continues.
- Held runs count as `paused` in the `omo-dag` footer value.

### 6.2 Tests

1. Given a held session with a queued task, then it is not started; after `resumed` it starts.
2. Given a running background task that settles while held, then no `task-result` is sent until
   `resumed`, then exactly one.
3. Given `resumed` with a smaller `pause_seq` than the hold, then nothing is released.
4. Given a running workflow run, when `paused`, then the run status is `paused`, it is marked
   held (not user-paused), its running nodes keep running and no further node starts; when
   `resumed`, the run continues with the next node.
5. Given a run paused explicitly before the hold, then `resumed` leaves it paused.
6. Given a held session, then `omo-task` reports the held tasks in `paused`.

**Real-surface check**: start a workflow with two sequential nodes, press Escape while node 1
runs; `/dag` shows the run `paused`; send a new prompt (which resumes the session); `/dag` shows
it running again and node 2 starts after node 1.

---

## 7. Message renderers, tool renderers and live progress (A10)

### 7.1 Message renderers

Register with `ExtensionApi::register_message_renderer` (`types.rs:6837`; examples:
`crates/builtins/maho-ext-terminal/src/restore_digest.rs:427`,
`crates/builtins/maho-ext-loop-guard/src/index.rs:216-224`).

Current custom types (**interface facts**, already written into users' session files):

| Custom type | Crate | Collapsed rendering | Expanded |
| --- | --- | --- | --- |
| `task-result` | maho-task | one row per task in the batch: status glyph and colour (success/warning/error), task id or name, agent, model, duration, spend if known; plus a dim line "N more in <manifest path>" when the batch overflowed | each task's output block (as in the message text) |
| `team-update` | maho-team | `[team <name>] <member> <state>` row and the progress line | output excerpt |
| `workflow-update` | maho-workflow | run name, run status, `done/total` nodes, failed node ids | full notice text |
| `workpool-aggregate` | maho-workpool | pool name, `ok/failed/total` items | per-key results |
| `task-category-unavailable` (new, §13) | maho-task | warning row with the category name | full text |
| `task-usage` (new, §14) | maho-task | hidden (not displayed) | — |

Legacy custom types that exist in sessions written by the old build (**interface facts**; render
them read-only so old sessions replay styled, never produce them): `senpi-task.completion`
(render like `task-result` from its text), `senpi-task.category-unavailable` (like
`task-category-unavailable`), `senpi-task.team-member-liveness` (one warning row with its text),
`senpi-task.usage` (hidden), `omo-senpi:wake` (one dim row). If a legacy message's `details` does
not have the expected shape, fall back to rendering its text content dimmed; never fail.

Rows must respect the render width (truncate with an ellipsis, never wrap a status row).

### 7.2 Tool renderers

Register the task tools with `register_tool_with_renderers` (`types.rs:6463`; `ToolRenderers` at
`types.rs:312`) instead of `try_register_tool` (`extension.rs:875-879`), and the same for the
addon tools (`workflow`, `workpool`, `team_*`):

- `task` call: agent, model or category, name, first line of the task (one line), `background`
  marker; for a batch, `N tasks` plus one line per item.
- `task` result: per task the status row of §7.1; collapsed output preview of at most 8 lines;
  expanded shows the full result.
- `task_output`, `task_list`, `task_resume`, `task_cancel`, `task_send`: one-line call summary
  (id/target, message length for `task_send`) and a compact result (status row or outcome kind).
- `workflow`: action and run id/name; result = run status row and node counts.
- `workpool`: action, pool id, item count; result = pool counts.
- `team_*`: team name and member; result = member status rows.

### 7.3 Live progress of foreground tasks

The `task` tool (and `task_resume` in the foreground) streams progress through the tool call's
update callback (`ToolCall::on_update`, `crates/maho-tools/src/definition.rs:243-247`): while
foreground children run, send a partial `ToolResult` whose text lists, per child, elapsed time,
turn count, tool-call count, spend (when known) and the §2 `activity` line. Source: the §2 live
fields. Rate: at most one update per 500 ms; one final update is not needed (the result replaces
it). The renderer of §7.2 shows the partial result as the running state.

### 7.4 Tests

1. Given a `task-result` message with two completed tasks and width 60, then the collapsed render
   has two rows each at most 60 visible columns, containing the task ids.
2. Given a `senpi-task.completion` message from an old session (hand-written fixture with plain
   text content and empty details), then it renders without error, showing its text.
3. Given a foreground `task` whose child produces three assistant turns, then `on_update` is
   called at least once with a partial result mentioning the turn count, and never more often
   than once per 500 ms (use a controllable clock, not sleeps).
4. Given `task` with `tasks: [a, b]`, then the call render lists both items.
5. Given an unknown details shape on any of the types, then the renderer falls back to text.

**Real-surface check**: in the TUI run a foreground `task` that takes ~20 s: the tool block shows
live elapsed/turn/activity updates; after it finishes, the block shows the status row and a
collapsed preview, expandable with the usual expand key. Resume an old session file containing
`senpi-task.completion` entries and see styled rows.

---

## 8. Foreground-to-background promotion (A11)

### 8.1 Behaviour

A foreground `task` must not hold the parent's turn longer than the prompt-cache-safe wait budget,
otherwise the parent's prompt cache expires. The budget comes from
`ToolContext::get_prompt_cache_safe_wait_seconds` (`crates/maho-tools/src/definition.rs:79`;
session implementation `crates/maho-core/src/agent_session.rs:2492`, computed by
`crates/maho-core/src/prompt_cache_budget.rs`; env override `PI_PROMPT_CACHE_SAFE_WAIT_SECONDS`,
**interface fact**, `prompt_cache_budget.rs:10`).

In `run_task_tool` (`crates/maho-task/src/extension.rs:475-530`, unbounded wait at `:512`):

- Budget `None` → wait without bound (today's behaviour).
- Budget `b` seconds → wait at most `b` seconds for all foreground children of the call
  (measured from the start of the wait). On expiry, every foreground child still active is
  **promoted**: its record becomes `background = true` (persisted), it now counts in §1 and §3,
  and its result will be delivered by §4. The tool returns at once with: the results of children
  that already finished, and for each promoted child one line stating its id, that it was moved to
  the background because the wait budget of `b` seconds ran out, and that its result will be
  delivered automatically (the model should continue or end its turn rather than poll).
  `details` gains `promoted: [<ids>]`.
- Cancellation during the wait keeps today's behaviour (cancel the foreground children).
- `task_resume` in the foreground follows the same rule.
- A budget of 0 or negative means promote immediately.

### 8.2 Tests

1. Given a budget of 1 s (injected through a test `ToolContext`) and a child that takes longer,
   then the tool returns after the budget with `details.promoted == [id]`, the record is
   `background: true`, and the later completion arrives as a `task-result` message. Drive the
   budget with a controllable clock or a child that only finishes when the test releases it;
   no fixed sleeps.
2. Given a budget larger than the child's runtime, then the result is returned inline and nothing
   is promoted.
3. Given no budget, then the tool waits until the child finishes.
4. Given a batch of two children where one finishes within the budget, then its result is inline
   and only the other is promoted.

**Real-surface check**: `PI_PROMPT_CACHE_SAFE_WAIT_SECONDS=5 mhc`, ask for a foreground task that
runs `sleep 30`: after ~5 s the tool returns a "moved to background" line, the footer shows
`1 task running`, and ~25 s later a `task-result` card arrives.

---

## 9. Extra `task` parameters (A12)

Add to the per-item schema (`task_item_properties`, `crates/maho-task/src/extension.rs:608-618`)
and to `spawn_request` (`:359-405`). Parameter names are **interface facts** (skills and users'
prompts use them):

| Parameter | Type | Behaviour |
| --- | --- | --- |
| `description` | string | Short human description of the task (one line, at most 120 characters kept). Stored as `TaskRecord.description` instead of the first line of the task text (`manager.rs:346-353`); used by `/tasks`, §1 items, §3 items, renderers. |
| `task_summary` | string | Very short label (at most 60 characters kept) shown wherever space is tight (footer items, panel rows, wake items). Stored as a new optional record field. Display preference: `task_summary`, else `name`, else `description`, else id. |
| `load_skills` | array of strings | Skill names whose `SKILL.md` body (front matter stripped) is prepended to the child's prompt, in order, each once, followed by a task heading, exactly as workflow nodes do. Reuse `maho_workflow::skills` (`DirSkillResolver`, `skill_roots`, `skill_prefix`, `crates/maho-workflow/src/skills.rs:1-80`) by moving that module into `maho-task` (workflow then re-uses it from there) so the crates do not depend on each other in a cycle. Search roots: as `skill_roots` with the agent dir `skills/` as the extra root (`crates/maho-cli/src/cli/delegation.rs` already computes it); the project's own roots (`<cwd>/.omo/skills`, `<cwd>/.agents/skills`) are searched only when the session's project is trusted (project trust gating, 2026-12-11). Missing skill: the task still runs; the tool result gets one warning line per missing name. Invalid names (path separators, `.`/`..`) are missing. Skills are materialized once at spawn; a resume does not re-add them. |
| `tools` | array of strings | Tool allowlist for the child, passed as the existing `RunSpec.tools` (`--tools`, `runner.rs:158-161`), intersected with what the agent definition allows; an empty array is invalid. Kept on the record for resumes (already, `record.rs:79-81`). |
| `apply` | boolean | Isolated tasks only: overrides `task.isolation.apply` for this task (apply the child's changes to the parent workspace when it finishes, or keep them). Ignored with a warning line when the task is not isolated. |
| `merge` | `"patch"` or `"branch"` | Isolated tasks only: overrides `task.isolation.merge` for this task. Invalid value → error before spawning. |

`apply`/`merge` need a per-task override channel into `WorkspaceIsolation`
(`crates/maho-task/src/isolation.rs:17-30`): extend `prepare` (or add a variant) with an optional
override value, and have `maho-isolation` (`crates/maho-isolation/src/lib.rs`, settings
`IsolationSettings`) apply it over the config for that task only. Record the overrides so
`finish` uses them.

`TaskScope::request` (`extension.rs:154-160`, used by workflow nodes and team members) accepts
the same parameters.

Tests:

1. `description: "Fix login"` → record `description == "Fix login"`, `/tasks` row shows it.
2. `task_summary` longer than 60 characters → stored truncated at 60.
3. `load_skills: ["s"]` with `<agent dir>/skills/s/SKILL.md` = front matter + "Body" → the
   child's prompt file starts with the skill block containing "Body" followed by the task text.
4. `load_skills: ["missing"]` → task runs; result text contains one warning naming `missing`.
5. `tools: ["read","grep"]` → child args contain `--tools read,grep`.
6. `isolated: true, apply: false` → the isolation keeps the changes instead of applying them;
   `apply` on a non-isolated task → warning line, task runs.
7. `merge: "squash"` → error, nothing spawned.

**Real-surface check**: ask the model to call `task` with `load_skills: ["debugging"]` and
`description: "probe"`; `/tasks` shows `probe`; the child's `<state>/<id>.prompt.md` (or its
session's first user message) begins with the skill body.

---

## 10. Fast-tier inheritance (A13)

### 10.1 Behaviour

When the parent session runs on the priority service tier ("fast mode", `ServiceTier::Priority`,
`crates/maho-ext-api/src/types.rs:1196-1203`; toggled by `/fast` and RPC `set_fast_mode`), a child
whose chosen model has a priority-tier catalog sibling runs on that sibling, so delegation does not
silently drop the user's speed choice.

- Parent tier: the effective service tier of the calling session
  (`ExtensionContext::current_effective_service_tier`, `types.rs:2639`). The task tool currently
  only sees a `ToolContext`; either register the task tools with
  `register_tool_with_extension_context` (`types.rs:6405`) or add an optional tier accessor to
  `ToolContext` next to `get_prompt_cache_safe_wait_seconds`.
- Sibling: for chosen model `provider/id` (not already ending in `-fast`), the catalog entry
  `provider/id-fast` qualifies only when it is the same provider, its catalog `serviceTier` is
  `priority` and its `upstreamModelId` (when present) equals `id`
  (`crates/maho-ai/src/model.rs:46`). The `-fast` suffix and the catalog field names are
  **interface facts** of the model catalog.
- Applied after `choose_model` (`crates/maho-task/src/models.rs:191`) to the primary model and to
  each fallback candidate independently; `model_source` gains a ` (fast)` suffix when changed.
- An explicit `model` parameter is still subject to inheritance (the user asked for fast mode for
  the whole session); a category/agent model on a provider without a sibling is unchanged.
- Resumes reuse the recorded model (unchanged rule from `task.md`).

### 10.2 Tests

1. Parent tier `priority`, chosen `p/m`, catalog has `p/m-fast` with `serviceTier: "priority"` and
   `upstreamModelId: "m"` → child model `p/m-fast`.
2. Same, but the sibling's `upstreamModelId` is `other` → `p/m`.
3. Parent tier `auto` → `p/m`.
4. Chosen model already `p/m-fast` → unchanged.
5. Sibling exists but is not in the available (credentialed) list → unchanged.

**Real-surface check**: with a provider whose catalog lists a `-fast` sibling, run `/fast` on,
delegate a task, `/tasks` shows the child's model id ending in `-fast`.

---

## 11. Marking delegated children for the keyword engine (A14)

### 11.1 Behaviour

A delegated child must never activate the keyword mode of `maho-ultrawork` from its own prompt
(the parent's directive already governs the work, and a child re-activating it fans out further).
Today `is_delegated` (`crates/maho-ultrawork/src/extension.rs:66-72`) only knows a session-context
`role` and two legacy env vars, and `maho-task` sets neither.

Rule: a process is a delegated child when **any** of these holds:
- `MHC_TASK_ID` is non-empty or `MHC_TASK_DEPTH` parses to a value > 0 (**interface facts**, set
  by `RunSpec::child_env`, `crates/maho-task/src/runner.rs:68-80`; names in
  `crates/maho-task/src/settings.rs:11-20`);
- the legacy markers already checked (`SENPI_TASK_MEMBER` present, `OMO_SENPI_TASK_RPC_CHILD=1`);
- a non-empty session-context `role`.

Place the env check where the legacy one is computed, `mit_keyword_factory`
(`crates/maho-cli/src/cli/default_extensions.rs:167-185`), so `maho-ultrawork` gains no
dependency on `maho-task`.

### 11.2 Tests

1. Env `MHC_TASK_DEPTH=1` → keyword input in that process is passed through without directive.
2. Env `MHC_TASK_ID=Fix` with depth unset → same.
3. No markers → keyword activates (regression).
4. `MHC_TASK_DEPTH=0` and no other marker → keyword activates.

**Real-surface check**: in the TUI, delegate a task whose prompt contains the keyword `ulw`; the
child's session file has no keyword-directive custom message; the same word typed in the parent
still activates it.

---

## 12. `/tasks --all` and detailed rows (A15)

### 12.1 Behaviour

`/tasks` (`crates/maho-task/src/extension.rs:883-893`, currently ignores its argument):

- No argument: tasks of this session (current behaviour, richer rows).
- `--all`: tasks of every session whose state directory lives under this agent dir's tasks root
  (`default_state_root`, `crates/maho-task/src/record.rs:401`), newest first; rows are grouped by
  owner session with a header line naming the session id. Read-only; no reconcile writes to other
  sessions' records.
- Unknown argument: an error notice naming the accepted form `/tasks [--all]`.
- Empty: "no tasks" notice that says whether it looked at this session or all sessions.
- The command description mentions `--all`.

Row content (one line each; omit absent parts):
display label (§9 preference) and the id in parentheses when different; status (with `held` when
§6 applies); agent; category or model, plus `fallback` when `model_source` says a fallback was
used; `bg`/`fg`; `pid:<n>` while running; `runs:<n>`; `turns:<n>` and `tools:<n>` (§2);
`$<spend>` when known; elapsed (`<s>s`, `<m>m<ss>s`, `<h>h<mm>m`) for running tasks or duration
for settled ones; and while running, the §2 `activity` excerpt (at most 50 visible characters).

`task_list` (tool) uses the same row format for this session.

### 12.2 Tests

1. Two sessions' state dirs with one task each → `/tasks` lists one, `/tasks --all` lists two with
   two session headers.
2. Running task with pid 4711, 4 turns, 7 tool calls, spend 0.37 → row contains `pid:4711`,
   `turns:4`, `tools:7`, `$0.37`, and the activity excerpt.
3. `/tasks --bogus` → error notice naming `/tasks [--all]`.
4. Row for a task whose `model_source` is `category:quick (fallback)` contains `fallback`.

**Real-surface check**: run two `mhc` sessions in the same agent dir, delegate a task in each;
`/tasks --all` in one of them shows both groups.

---

## 13. Category-unavailable warning (A16)

### 13.1 Behaviour

When a task (or workflow node, team member, workpool worker) asks for a category whose configured
models are all unusable (no credentials/not in the available list) and the choice therefore falls
back to the parent model, the user is told once per session per category.

- Trigger: `choose_model` (`models.rs:191`) for a configured, enabled category ends with no
  candidate from the category's own list available. (An unknown or disabled category is already an
  error, unchanged.)
- Gate: `categories.<name>.warn_unavailable` (boolean) when set, else
  `task.warnings.unavailable_categories` (default `true`) (**interface facts**,
  `crates/maho-config/src/schema.rs:258,361-362`; `config-keys.md` lines 117, 249-250).
- Once per (session id, category name) per process.
- Output: a warning notification in the UI (`ctx.ui.notify(.., Warning)`) and a displayed custom
  message of type `task-category-unavailable` with `trigger_turn: false` (it informs, it does not
  start a turn). Required facts in the text: the category name, the models it tried in order, the
  providers among them that have no usable credentials, and the model actually used. `details`:
  `category`, `attempted` (array of model refs), `missing_providers`, `used_model`.
- The task itself still runs on the fallback.

### 13.2 Tests

1. Category `quick` configured with `x/a` only, `x` has no credentials, parent `y/b` → task runs on
   `y/b`, one warning notification and one `task-category-unavailable` message with
   `details.category == "quick"`, `missing_providers == ["x"]`.
2. Second task with `quick` in the same session → no second warning.
3. `task.warnings.unavailable_categories: false` → no warning.
4. `categories.quick.warn_unavailable: true` overriding a global `false` → warning.
5. Category whose first model is available → no warning.

**Real-surface check**: configure a category whose only model uses a provider you are not logged
into, delegate a task with that category; the TUI shows a warning toast and a warning card; a
second delegation shows nothing new.

---

## 14. Once-per-session usage guidance (A18)

### 14.1 Behaviour

Before the first agent turn of a session in which the `task` tool is registered (depth gate
passed), inject one hidden context message (custom type `task-usage`, `display: false`) via the
`BeforeAgentStart` event result (`types.rs:3004-3035`). Exactly once per session id per process
(a reload does not repeat it for the same session; a new session gets it again).

Required facts the text must carry (own wording and own order, no other content; do not model it
on any earlier build's hint text):
- the model never needs to poll for background results: §4 delivery applies whether the session
  is idle or a turn is in progress;
- the purpose of each control surface: `/tasks` (this session's list), `task_output` (an
  occasional look at one task), `task_send` (message or redirect a task), `task_cancel` (stop
  one);
- team member messages follow the same delivery, and members are addressed with `task_send`;
- finishing the turn while children are still running is allowed once nothing else is left to do.

Switch: boolean CLI flag `omo-task-usage-hint`, default on, `--no-omo-task-usage-hint` disables
(**interface fact**, the flag name of the previous build), registered with `api.register_flag`.

### 14.2 Tests

1. First `BeforeAgentStart` of a session → result carries a `task-usage` message, `display: false`.
2. Second turn of the same session → none.
3. `--no-omo-task-usage-hint` → none.
4. Session at a depth where the task tools are not registered → none.

**Real-surface check**: start `mhc`, send one prompt, then inspect the session file: exactly one
`task-usage` custom entry before the first assistant message; nothing visible in the TUI.

---

## 15. Disable switch (A19)

### 15.1 Behaviour

Users can switch the delegation tools off:

- `disabledBuiltinExtensions: ["task"]` in settings (and `enabledBuiltinExtensions` lists without
  `task`) removes the `task` factory and with it every addon tool (`workflow`, `workpool`,
  `team_*`) and their commands. `"workpool"` removes the worker-side workpool extension.
  Today `BuiltinExtensionSelection::is_active`
  (`crates/maho-cli/src/cli/default_extensions.rs:218-226`) returns true for every id outside
  `BUILTIN_EXTENSION_IDS` (`extension_registry.rs:25`), so MIT factories (`<builtin:task>`,
  `<builtin:workpool>`, `default_extensions.rs:93-99,125-132`) cannot be filtered. Make the MIT
  factory ids `task` and `workpool` selectable (do not open every MIT id; others are out of scope).
- CLI flag `omo-task` (boolean, default true; `--no-omo-task` disables) (**interface fact**): when
  false for the session, the task extension registers no tools, commands, renderers, status or
  wake sources (but still answers `wake_source_state_request` with `activeCount: 0`, so consumers
  never wait on it).

### 15.2 Tests

1. Settings `disabledBuiltinExtensions: ["task"]` → the assembled factory list has no
   `<builtin:task>`; the session's tool list has no `task`, `workflow`, `workpool`, `team_create`.
2. `enabledBuiltinExtensions: ["task"]` → task present (and selection still filters senpi ids as
   today).
3. `--no-omo-task` → no `task` tool; `wake_source_state_request` answered with 0.
4. Default → tools present (regression).

**Real-surface check**: `mhc --no-omo-task -p "list your tools"` (or the tools listing command)
shows no `task`; with `"disabledBuiltinExtensions": ["task"]` in settings the same.

---

## 16. `task.*` keys and `exclude_models` (A20)

The schema accepts these keys (`crates/maho-config/src/schema.rs:319-362`, `config-keys.md`
lines 234-250) but nothing reads them. Decision per key:

| Key | Decision | Behaviour |
| --- | --- | --- |
| `task.global_concurrency` (default 8) | implement | Upper bound on children running at once **per process** across all task managers (today `default_concurrency` is per manager, `settings.rs:94-98`). Queued tasks wait for a slot. 0 = unlimited. |
| `task.provider_concurrency` (map provider → int) | implement | Per-provider bound on running children (by the chosen model's provider), in addition to the global/default bounds. Missing provider = unlimited. 0 = unlimited. |
| `task.model_concurrency` (map `provider/model` → int) | implement | Same per model ref. |
| `task.resume_children` (default true) | implement | §5 re-attach switch. |
| `task.reattach_on_reconcile` | fold into `resume_children` | When set, it is read as an alias of `resume_children` (explicit `resume_children` wins). |
| `task.warnings.unavailable_categories` | implement | §13. |
| `task.ttl_ms` (default 86400000) | implement | Settled, delivered task records (and their `.md`, `.log`, `.prompt.md`, session files) older than `ttl_ms` since `finished_at_ms` are removed at session start for this session's state dir. Active or undelivered records are never removed. |
| `task.stall_notice_ms` (default 1800000, 0 = never) | implement | A running background child whose transcript recorded nothing new for this long is reported to the parent once per silence; new activity arms the next notice. The child is not stopped. |
| `task.default_execution_mode`, `task.process_runner`, `task.host_engine_policy`, `task.host_idle_exit_ms`, `task.host_shard_prewarm`, `task.residency_max_children`, `task.resident_idle_timeout_ms` | do not implement | They configure an in-process/host-daemon child runner and resident children, which the MIT design deliberately replaced by one child process per run (`task.md` §1). Keep them accepted (users' files must still load) but make the config loader emit one startup notice per key present, saying the key has no effect in this build and can be removed. Mark them deprecated in `config-keys.md` and the generated schema. |
| `exclude_models` (array of strings; top level, harness blocks and profiles) | implement | See below. |

`exclude_models` (**interface fact**: key name, array of model patterns; accepted wherever the other
sections are):

- Not declared in `crates/maho-config/src/schema.rs` today, so users' files containing it get an
  unknown-key notice and the value is ignored. Declare it (array of strings, wherever the other
  sections are accepted; absent means empty) and add it to `config-keys.md`.
- Each entry is a `provider/model` pattern where `*` matches any run of characters (including
  `/`); matching is case-sensitive on the full `provider/model` string.
- The list in the view is the union of every layer's `exclude_models` (config.md §9): a project
  file can add patterns and can never remove one the user lists.
- Every delegated model choice (`choose_model`: explicit `model`, category lists, agent models,
  fallbacks, and the appended parent model) drops candidates that match. If an explicit `model`
  matches, the task fails before spawning with an error naming the pattern. If every candidate is
  excluded, the task fails with an error listing the excluded candidates (no silent fallback to an
  excluded parent model).
- Other consumers of model choice in the MIT tree (model profile, memory lanes) are out of this
  spec; list them as follow-ups.

Tests:

1. `global_concurrency: 1`, two managers each starting a task → second waits until the first
   settles (await the settle event; no sleeps).
2. `provider_concurrency: {"x": 1}`, two tasks on `x/*` and one on `y/*` → `y` runs alongside the
   first `x`, second `x` queued.
3. `ttl_ms: 1000` with a settled, delivered record finished 2 s ago (fixed clock) → removed at
   session start; an undelivered one → kept.
4. `process_runner: "host"` in the user file → one startup notice naming the key; config still
   loads.
5. `exclude_models: ["deepseek/*"]`, category list `deepseek/a`, `x/b` → child model `x/b`.
6. `exclude_models: ["x/b"]` and explicit `model: "x/b"` → error naming `x/b`, nothing spawned.
7. `exclude_models` present → no unknown-key notice.

**Real-surface check**: put `"exclude_models": ["<provider>/*"]` for the provider of a category's
first model in `~/.omo/omo.jsonc`, start `mhc` (no unknown-key notice), delegate with that
category; `/tasks` shows the second model. Put `"task": {"process_runner": "host"}` and see the
no-effect notice at startup.

---

## 17. RPC: `omo.task.*`, `omo.dag.*`, `omo.modelRouting.resolve` (A21)

### 17.1 Scope and recommendation

External RPC clients (desktop app, ferryx) used these methods; no consumer exists inside this
repository (only `crates/maho-ext-host/tests/runner.rs` names them). Task ids changed format
between builds (old opaque ids, now CamelCase names), so byte-compatibility with old clients is
impossible anyway. **Recommendation**: restore the method and event names (**interface facts**)
with the contract below, versioned `schemaVersion: 1`, registered through
`ExtensionApi::rpc_handle` (`types.rs:6334`) and events through `rpc_emit` (`types.rs:6381`).
Confirm with the client owners before investing in more fields (Open questions).

The numeric request bounds and payload caps in §17.2–§17.3 (message and reason lengths, `tail_lines`,
`limit` ranges and defaults, the 256-snapshot cap, the 32000-unit string cap) are **interface
facts**: they are the limits external clients of the previous build were written against, kept so
those clients see the same acceptance and truncation behaviour.

All responses are JSON objects. Common error shape for `omo.task.*`:
`{"kind": "invalid_arguments" | "not_found" | "unavailable", "reason": <text>}`; for `omo.dag.*`
and model routing: `{"ok": false, "error": {"code": <code>, "message": <text>}}` and success
`{"ok": true, "value": ...}`. These kind/code strings are interface facts.

### 17.2 `omo.task.*` (maho-task)

Scope: tasks owned by the session the RPC connection is attached to; any other id → `not_found`.
No session → `unavailable`.

| Method | Request | Success response |
| --- | --- | --- |
| `omo.task.send` | `{"to": <task id or name>, "message": <non-empty string, at most 32 KiB>}` | the `task_send` outcome details (`task-control.md` §1: `steered`, `queued`, `revived`, ...) |
| `omo.task.cancel` | `{"task_id": <id>, "reason"?: <string, at most 2000 chars>}` | the `task_cancel` outcome details |
| `omo.task.output` | `{"task_id": <id>, "mode"?: "status" \| "tail" \| "full", "tail_lines"?: 1..1000}` | `{"task": <snapshot>, "output"?: <text>}`; `status` = snapshot only, `tail` = last `tail_lines` (default 40) lines of `<id>.md` or the log while running, `full` = the result text (capped at 32000 UTF-16 units with `output_truncated: true`) |

Event `omo.task.updated` with `{"parent_session_id": <id>, "tasks": [<snapshot>...],
"truncated_tasks"?: <n>}` emitted after any §1.5 change, de-duplicated (no event when the payload
equals the last one). At most 256 snapshots: all active tasks first (most recent), then the most
recent settled ones; `truncated_tasks` = how many were left out.

Snapshot fields: `task_id`, `name`, `description`, `task_summary`, `agent`, `category`, `model`,
`status`, `background`, `pid`, `runs`, `started_at_ms`, `finished_at_ms`, `cost_usd`, `turns`,
`tool_calls`, `activity`, `error` (absent fields omitted; strings capped at 32000 UTF-16 units).

### 17.3 `omo.dag.*` (maho-workflow)

| Method | Request | Success `value` |
| --- | --- | --- |
| `omo.dag.list` | `{"limit"?: 1..256 (default 100), "statuses"?: [run statuses]}` | `{"runs": [{"runId","name","parentSessionId","status","createdAt","updatedAt","counts"}], "limit"}`; `counts` = node counts by node state |
| `omo.dag.snapshot` | `{"runId"}` | the run: id, name, status, nodes (id, state, task id, attempts, error), timestamps |
| `omo.dag.history` | `{"runId", "sinceSeq"?: >=0, "limit"?: 1..1000 (default 256), "throughSeq"?}` | `{"events": [...], "nextSeq", "highWaterSeq"}` read from the run journal (`maho-workflow` store) |
| `omo.dag.subscribe` | as history | `{"schemaVersion": 1, "eventName": "omo.dag.event", "snapshot", "highWaterSeq", "page"}`; afterwards every journal append of the session's runs is emitted as event `omo.dag.event` with `{"runId", "seq", "type", "data"}` |

Run statuses are the `RunStatus` strings (`state.rs:10-29`): `pending`, `running`, `paused`,
`completed`, `failed`, `cancelled`. Error codes: `invalid_arguments`, `run_not_found`,
`run_not_owned` (run of another session), `history_unavailable` (journal unreadable).

### 17.4 `omo.modelRouting.resolve`

Request ignored. Answer: `{"schemaVersion": 1, "rows": [...]}` where each row describes how a
delegated task would pick its model **now**: `{"kind": "agent" | "category", "name",
"source", "model", "candidates": [<model ref>...], "available": [<bool per candidate>],
"excluded": [<model refs removed by exclude_models>]}`, computed with the same `choose_model` rules
as §10/§16 (fast inheritance included) for every discovered agent and configured category.
Errors (`{"kind": "error", "code", "message"}`): `cwd_unavailable` (the session cwd is not a
directory), `config_invalid` (a config layer could not be read or parsed; message lists them),
`registry_unavailable` (no model list yet). Owner crate: `maho-task` (it owns `choose_model`).

### 17.5 Tests

1. `omo.task.output` with an id of another session → `{"kind":"not_found",...}`.
2. `omo.task.send` with an empty message → `invalid_arguments`.
3. Starting a background task → one `omo.task.updated` event containing it; a field-identical
   change → no second event.
4. `omo.dag.list` with `statuses: ["bogus"]` → `ok:false`, `invalid_arguments`.
5. `omo.dag.snapshot` for a run of another session → `run_not_owned`.
6. `omo.dag.subscribe` then a node settling → at least one `omo.dag.event` with a higher `seq`.
7. `omo.modelRouting.resolve` with one category `{models:["x/a","y/b"]}` and only `y` credentialed
   → its row has `available: [false, true]` and `model: "y/b"`.

**Real-surface check**: start `mhc --mode rpc`, send an extension request frame for
`omo.dag.list` (the RPC host's extension-request command) and see `{"ok":true,"value":{"runs":[],...}}`;
start a task through a prompt and observe `omo.task.updated` frames on stdout.

---

## 18. Stale comments and docs (A22)

Edit text only; no behaviour.

- `crates/maho-cli/src/cli/delegation.rs:3-4`: remove the clause saying the `omo` build mounts its
  own task tools (there is one build).
- `crates/maho-cli/src/cli/doctor_mit.rs:4`: remove the sentence about the `omo` build's own
  doctor module.
- `docs/parity.md` (footer activity rows, around lines 88-95): it describes the `omo-task`/`omo-dag`
  merge; it becomes accurate once §1 lands. If §1 is not landed in the same change, add a note
  that nothing publishes these keys yet.
- `docs/divergences.md` row UX-2 (line ~39): re-read after §1/§7; keep the upstream description,
  correct only statements about mhc behaviour that do not hold.
- `team.md` §3.5 delivery wording (see §4).
- Search the docs and help text for `--no-omo-task`, `omo-task-usage-hint`, `/tasks --all`; once
  §12, §14, §15 land, document them in `docs/cli.md`.

Test: none (prose). Check: `rg -n "omo\` build" crates/maho-cli/src/cli/delegation.rs
crates/maho-cli/src/cli/doctor_mit.rs` returns nothing.

---

## Leak self-check

- [x] No fenced code block from the SUL tree; the only literal snippets are JSON payload shapes
      that are interface facts already consumed by MIT code in this tree (footer, core
      `WakeSourceTracker`, side panel) or RPC wire names.
- [x] No sentence translates or paraphrases a SUL comment, doc comment or prompt. The usage
      guidance (§14) and the warning (§13) are specified as lists of required facts; the wording is
      left to the implementer.
- [x] No table mirrors a SUL constant table row for row except the marked interface facts
      (status keys, wake source names, custom message types, flag names, RPC method/event names,
      error code strings, `task` parameter names, config keys). The count mapping (§1.3), window
      and clearing rules (§1.4), delivered marker (§5), hold behaviour (§6), sibling rule (§10),
      row format (§12) and RPC payloads (§17) are designed here and differ from the old build
      where noted (for example the old footer counted a session's tasks forever; this spec uses a
      window; the old RPC used opaque ids).
- [x] Proposed internal identifiers are neutral (owner-kind marker, change listeners, delivered
      marker, `task-category-unavailable`, `task-usage`). OmO-derived names appear only where
      they are external interfaces (`omo-task`, `omo-dag`, `senpi-task`, `omo-task-usage-hint`,
      `omo.task.*`, legacy custom types), per the repository owner's exception.
- [x] OmO-original features are present only by the owner's explicit exception (keyword engine
      marking §11, usage guidance §14, RPC §17).

## Open questions

1. §4: should `workflow-update` and `workpool-aggregate` notices also move to steer delivery for
   consistency? This spec leaves them on follow-up.
2. §5: on resume of an interactive session, should found results trigger a turn immediately
   (this spec: yes) or be attached to the user's next prompt?
3. §6: running background children keep running while the session is held (results are held
   instead). If the owner wants them suspended, the runner needs a stop/continue signal per
   platform (and Windows has no portable equivalent). The core also offers run fences
   (`AgentSession::fence_run`, `agent_session.rs:8673`); whether tasks should register them was
   not investigated.
4. §10: an explicit `model` is inherited onto its `-fast` sibling in this spec; confirm that the
   owner prefers that over respecting the explicit id literally.
5. §16: the "no effect" notice for runner/residency keys versus removing them from the schema with
   a migration — this spec keeps them loadable to avoid breaking users' files.
6. §17: which external clients (desktop, ferryx) still call these methods, and which fields they
   read. The payloads here are minimal; extend only on a concrete client need.
7. §1.3 counts team members and workpool workers in `omo-task`; if the side panel or a team view
   already shows them prominently, the owner may prefer to exclude them from the footer too.

## Leak review (2026-12-10)

Reviewer: clean-room spec reviewer (separate session from the writer). Compared against the SUL
sources under `crates/omo/components/maho-omo-task/**` and `crates/omo/senpi-task/**` in the
pre-removal tree. Owner exception applied: OmO-original features and their externally visible
names are in scope.

| Checklist item | Result |
| --- | --- |
| No fenced code block from the SUL tree | pass (the spec has no fenced code; inline JSON shapes are interface payloads already consumed by MIT code or wire names) |
| No translation/paraphrase of SUL comments, doc comments or prompts | **fixed**: §14 listed the required facts of the usage hint in the same order and nearly the same wording as the old hint text (idle woken / next tool boundary / `task_output` for one status check / `task_send` steers, `task_cancel` ends / end the turn). Rewritten as neutral, reordered facts with an explicit instruction not to model the text on the earlier hint. Other sections pass. |
| No SUL constant table mirrored row-for-row unless marked | **fixed**: §17's request bounds and caps (reason length 2000, `tail_lines` 1..1000, `omo.dag.list` limit 1..256 default 100, history limit 1..1000 default 256, 256 snapshots, 32000 UTF-16 unit caps) equal the old RPC codec's constants but were not marked. They are kept (client compatibility, owner decision Q6) and are now explicitly marked as interface facts. All other tables (§1.3 counting, §2.2 fields, §9 parameters, §16 key decisions) are designed here or list interface names. |
| No SUL test vectors reused as test values | **fixed**: §12.2 test 2 used spend `0.12` and `tools:5`, both values of the old status-row golden file and renderer tests; replaced with pid 4711, 4 turns, 7 tool calls, spend 0.37. Other test literals were grepped against the old task tests and goldens; remaining overlaps are interface names only (`omo.dag.event`, `category:quick`, `activeCount`). |
| No proposed identifier is an OmO-internal name | pass (references to existing identifiers are MIT HEAD code; `started_at_ms`/`delivered_at_ms` are record JSON fields; no SUL struct/fn/module name is proposed) |
| OmO-original features | present by owner exception only (§11, §14, §17) |

Changes made: §14 required-facts list rewritten; §17.1 gained the interface-fact note for the
numeric bounds; §12.2 test 2 values replaced.
