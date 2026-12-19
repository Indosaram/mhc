# ulw-loop CLI, loop and plan continuation, claim receipts, legacy kill switches, skill pointers

Status: behaviour spec for the MIT profile. It restores features the `crates/omo` removal
(973103fe7) took out. Under the repository owner's exception to README rules 3 and 4, these
features are specified **even though they are OmO-original**. Externally visible names (CLI words,
flags, env names, file paths, JSON keys, status keys, custom message types, error codes) are kept
verbatim because shipped skills, user scripts and saved sessions depend on them. Internal
identifiers (crates' types, functions, modules) must be neutral and must not reuse any SUL
identifier.

Inputs used: the shipped skills `assets/omo-latest/skills/{ulw-loop,ulw-execute,ulw-plan}/**`
(interface contract), the HEAD MIT tree, the audit reports and the defect list. The pre-removal
SUL tree was read **for understanding only**. No code, comment, prompt text or test vector from
it is reproduced here. Every message text below is described by the facts it must carry; the
implementer writes its own wording.

| Defect | What is restored | Section |
| --- | --- | --- |
| B1 | `mhc ulw-loop` CLI: subcommands, flags, JSON outputs, `.omo/ulw-loop/<session-id>/` state, session scope, lock, error codes, evidence/attempt layout | §2 |
| B2 | ulw-loop session hook: steering reminder, automatic continuation (`omo-senpi:ulw-continuation`), cap and stop rules, footer status key `ulw-loop`, run-completion report | §3 |
| B3 | ulw-execute plan continuation over `.omo/boulder.json`: reminder, continuation (`omo-senpi:ulw-execute-continuation`), disable flags, `$start-work` tip | §4 |
| B4 | claim-receipt: verdict entries, nudge, gate-reviewer flags, `--omo-senpi-claim-receipt-nudge` | §5 |
| B5 | `--maho-omo-disabled`, `--omo-senpi-<component>-disabled`, `OMO_SENPI_DISABLED` as compatibility aliases | §6 |
| D5 | skill pointers for `ulw plan` / `ulw loop` / `ulw research` prose | §7 |
| — | Items deliberately not restored as-is | §8 |
| — | Leak self-check | §9 |
| — | Open questions | §10 |

## 1. Placement in the HEAD tree

| Piece | Crate / file (new or existing) | Hook into HEAD |
| --- | --- | --- |
| ulw-loop state machine and CLI | **new MIT crate `crates/maho-ulw-loop`** (library; the name was offered by the owner). Modules (neutral names): `scope`, `store` (revisions, views, lock), `model` (plan, story, criterion, ledger entry), `commands` (one per subcommand), `gate` (quality gate), `driver` (driver-goal snapshot), `steer`, `batches`, `handoff` (instruction text), `cli` (argv parsing, output). `PROVENANCE.md` names method C and this spec's commit. | `crates/maho-cli/src/main.rs`: add an early entry next to `run_mit_home_entry` (call site main.rs:187, function main.rs:928). It must run before `root_metadata_output` and before any extension loading, so `mhc ulw-loop ...` never becomes a chat prompt. Add the crate to the workspace and to `maho-cli` dependencies. |
| Loop session hook (B2) | `crates/maho-ulw-loop/src/session.rs`, one `Extension` | Register a factory `"ulw-loop"` in `mit_config_factories` (`crates/maho-cli/src/cli/default_extensions.rs:112-165`). Footer key `ulw-loop` is already reserved at `crates/maho-interactive/src/components/footer.rs:102` (fold priority 75), and line 282 already colors it Accent. |
| Plan continuation (B3) | `crates/maho-ulw-loop/src/plan_continuation.rs` (the B2 hook needs its "continuable work" reader for precedence, so both live in one crate; `maho-workflow` is DAG-only and stays untouched) | factory `"ulw-execute-continuation"` in `mit_config_factories`. |
| Turn-outcome gate shared by B2/B3/B4 | `crates/maho-ultrawork/src/turn_outcome.rs` (pub fn) | used by maho-ulw-loop and by the claim-receipt module. |
| Claim receipt (B4) | `crates/maho-ultrawork/src/receipts/` (classify, evidence timeline, match, record), extension `ReceiptCheckExtension` | factory `"claim-receipt"` in `mit_config_factories`. |
| Legacy kill switches (B5) | `crates/maho-cli/src/cli/legacy_switches.rs` (new), plus one alias line in each restored extension | registered as hidden flags through `ExtensionApi::register_flag_hidden` (`crates/maho-ext-api/src/types.rs:6773`). |
| Skill pointers (D5) | `crates/maho-skills/src/pointers.rs` (new), extension `SkillPointerExtension` | factory `"skill-pointers"` in `mit_config_factories`; detection reuses `maho_core::reserved_keywords::find_reserved_keyword_spans` (`crates/maho-core/src/reserved_keywords.rs:273`); the skill root comes from `maho_skills::root::RootResolver` (`crates/maho-skills/src/root.rs`). |
| Docs / help / tips | `crates/maho-cli/src/cli/help.txt:19` (keep), `docs/cli.md:28` (keep), `docs/configuration.md:66,142-143` (correct), `crates/maho-interactive/src/tips/catalog/subagent_tips.rs:16-21` (fix tip) | `crates/maho-cli/tests/help_fast_path.rs:49` keeps `ulw-loop` in `ALL_SUBCOMMANDS`. |

Relevant HEAD APIs: event kinds `SessionStart`, `SessionBeforeSwitch`, `SessionShutdown`, `Input`,
`ToolCall`, `ToolResult`, `AgentEnd`, `AgentSettled`, `AgentBeforeSettle`, `SessionCompact`
(`crates/maho-ext-api/src/types.rs:873-975`). `AgentEnd { messages, aborted, will_retry, .. }`
is at types.rs:3388, `AgentBeforeSettle { entries, should_continue, context }` at types.rs:3472,
and `InputEvent { text, images, source, streaming_behavior }` at types.rs:3052.
`ExtensionContext.goal_store_file` is at types.rs:2533.
`LifecycleApi::mark_run_completed` is at `crates/maho-ext-api/src/lifecycle_api.rs:28`.
The driver goal is read through `maho_ext_goal::store_ref::context_goal_store_ref` +
`persistence::read_goal_file` (`crates/builtins/maho-ext-goal/src/store_ref.rs:4`,
`persistence.rs:33-41`).
The session id is exported to shells as `PI_SESSION_ID` by the bash tool
(`crates/builtins/maho-ext-terminal/src/tools/bash.rs:99`) and to eval kernels
(`crates/maho-codemode/src/kernels/session_env.rs:5`). HEAD sets no idle-injection coordinator, so
continuations use `send_message` with `trigger_turn: true`, `deliver_as: FollowUp`.

---

## 2. B1 — `mhc ulw-loop` CLI

### 2.1 Entry and dispatch

- `mhc ulw-loop` with no further word, `help`, `--help` or `-h` prints the usage to stdout and exits 0.
- `mhc ulw-loop <word>` where `<word>` is not a subcommand: with `--json` anywhere after it, print a
  JSON error with code `ULW_LOOP_SUBCOMMAND_UNKNOWN` to stdout and exit 1. Without `--json`, print
  the usage and exit 1.
- The subcommands are `help`, `create-goals`, `status`, `complete-goals`, `checkpoint`, `steer`,
  `add-goal`, `criteria`, `record-evidence` and `record-review-blockers`.
- The CLI runs synchronously in the `mhc` process. It loads no extensions, starts no session and
  never reads model or auth config. Its exit code is the process exit code.
- The usage must list, one line each, every subcommand with the flags of §2.6, plus a closing
  paragraph that states two things:
  - the session-scope rule: `--session-id <id>` or one of the env names, with state living under
    `.omo/ulw-loop/<id>/`;
  - that `status --json` reports `currentAttemptDir`, the place for quality-gate artifacts.

### 2.2 Session scope (mandatory for every subcommand except `help`)

The scope is resolved before any subcommand-specific validation:

1. If `--session-id` appears, as `--session-id <v>` or `--session-id=<v>`, its value is used.
   An absent or blank value fails with `ULW_LOOP_SESSION_ID_REQUIRED`. The message says the flag
   needs a non-empty value and that subprocess, eval and hook contexts do not inherit the session
   env, and it gives an example invocation.
2. Otherwise the env names are tried in order: `OMO_ULW_LOOP_SESSION_ID`, `CODEX_SESSION_ID`,
   `CODEX_THREAD_ID`, `PI_SESSION_ID`. The first value whose normalized form (below) is non-empty
   wins.
3. Otherwise the command fails with `ULW_LOOP_SESSION_SCOPE_REQUIRED`. The message explains that
   the shared `.omo/ulw-loop` root is never used implicitly, names the env variables and the flag,
   and, when any exist, lists the existing session directories.

**Normalization of a session id into a directory name:**
- Split on `/` and `\`, drop empty, `.` and `..` segments, and join the rest with `-`.
- Map every character outside `[A-Za-z0-9._-]` to `-` and collapse runs of `-`.
- Strip leading `.` characters, then strip `.` and `-` from both ends.
- An empty result means "no id".

Examples (own): `a/b` → `a-b`; `../x y` → `x-y`; `..` → none.

**Existing session ids** are the names of the sub-directories of `.omo/ulw-loop/`, excluding
`revisions`, `tmp` and dot-names, sorted.

All paths are relative to the current working directory (the "repo root"). No git discovery is
done.

### 2.3 Argument conventions

- Boolean flags: `--json`, `--force`, `--from-stdin`, `--retry-failed`, `--print-template`,
  `--no-advance`.
- A value flag is read as `--flag value` or `--flag=value`. In the space form, a next token that
  starts with `--` is **not** taken as the value; that flag is then treated as absent. A value
  that starts with `--` must use the `=` form.
- Required values are trimmed. A blank value counts as missing.
- `--goal` is an accepted alias of `--goal-id`, for steering only.
- A *JSON-or-path* value is parsed as inline JSON when its trimmed text starts with `{` or `[`.
  Otherwise it is read as a file path (relative to cwd) whose content must be JSON.
- **Output:**
  - `--json`: exactly one pretty-printed JSON document on stdout. Success documents carry
    `"ok": true`. Errors print `{"ok": false, "error": {"code", "message", "details"?}}` to
    **stdout** and exit 1.
  - Without `--json`: success is printed as short human text on stdout, and errors go to stderr
    as one line prefixed `[ulw-loop] ` followed by the message. Exit code 1.

### 2.4 On-disk layout (interface fact)

```
.omo/ulw-loop/<sid>/
  brief.md          materialized view: the brief text, trailing newline
  goals.json        materialized view: the plan (pretty JSON + "\n")
  ledger.jsonl      materialized view: one compact JSON ledger entry per line
  revisions/NNNNNNNN.json   immutable revision records (8-digit zero-padded revision number)
  tmp/              scratch for atomic writes
  .state.lock       lock record while a mutation runs
  .state.lock.guard OS lock target
.omo/evidence/ulw/<sid>/                       evidence root
.omo/evidence/ulw/<sid>/<goalId>/a<attempt>/   current attempt directory
```

**Plan document (`goals.json`; also the `plan` field of a revision record):**

| Key | Type / values |
| --- | --- |
| `version` | `1`. Required. |
| `revision` | integer, number of the revision that produced it |
| `brief` | string |
| `ledgerResetRevision` | integer; ledger entries of earlier revisions are hidden |
| `evidenceLayoutVersion` | `2` for plans created by this implementation; absent = layout 1 |
| `createdAt`, `updatedAt` | RFC 3339 UTC with milliseconds, `Z` |
| `briefPath`, `goalsPath`, `ledgerPath` | repo-relative paths, e.g. `.omo/ulw-loop/qa7/goals.json` |
| `codexGoalMode` | `aggregate` (default for new plans) or `per_story`. Absent means `per_story` (legacy). |
| `codexObjective` | aggregate-mode objective the driver goal must carry |
| `codexObjectiveAliases` | string[]; other objectives accepted as equal |
| `acknowledgedDriverObjectives` | string[]; whitespace-normalized driver objectives already warned about |
| `aggregateCompletion` | `{status:"complete", completedAt, evidence, codexGoal?}` |
| `activeGoalId` | id of the in-progress story, if any |
| `validationBatches` | `[{batchId, memberIds[], finalGoalId}]` |
| `goals` | array of stories. Required. |

**Story:**
- `id`, `title`, `objective`, `status`, `successCriteria[]`, `attempt` (integer), `createdAt`,
  `updatedAt`.
- Optional: `startedAt`, `completedAt`, `failedAt`, `reviewBlockedAt`, `evidence`,
  `failureReason`, `steeringStatus` (`superseded` | `blocked`), `supersededBy[]`, `supersedes[]`,
  `blockedReason`, `blockerSignature`, `blockerOccurrenceCount`, `requiredExternalDecision`,
  `nonRetriable`, `steeringEvidence`, `steeringRationale`.
- Story `status` values: `pending`, `in_progress`, `complete`, `failed`, `blocked`,
  `review_blocked`, `needs_user_decision`.

**Criterion:**
- `id` (`C001`, `C002`, …), `scenario`, `userModel` (`happy` | `edge` | `regression` |
  `adversarial`), `expectedEvidence`, `essential` (bool; absent = true), `capturedEvidence`
  (string or `null`; always present), `status` (`pending` | `pass` | `fail` | `blocked`).
- Optional: `capturedAt`, `notes`, `artifacts[]`.

**Ledger entry:**
- Always: `at`, `kind`.
- Optional: `revision`, `id` (`<revision>-<sequence>`), `goalId`, `criterionId`, `status`,
  `criterionStatus`, `message`, `codexGoal`, `evidence`, `capturedEvidence`, `artifacts`,
  `qualityGate`, `steering`, `before`, `after`, `mutationKind`, `idempotencyKey`,
  `blockerSignature`, `blockerOccurrenceCount`, `requiredExternalDecision`.
- Kinds used: `plan_created`, `goal_started`, `goal_completed`, `goal_blocked`, `goal_failed`,
  `goal_needs_user_decision`, `goal_retried`, `aggregate_completed`, `goal_added`,
  `steering_accepted`, `steering_rejected`, `criteria_revised`, `goal_review_blocked`,
  `blocker_recorded`, `evidence_captured`, `criterion_failed`, `criterion_blocked`,
  `batch_closed`, `batch_updated`.
- Readers must also accept `goal_resumed`, `aggregate_objective_migrated` and
  `final_review_failed` in old ledgers.

**Revision record:** `{"version":1,"revision":N,"plan":<plan with revision N and brief>,"ledger":[entries of this revision]}`.

Own example (a story with one criterion, abbreviated):

```json
{"version":1,"revision":3,"evidenceLayoutVersion":2,"codexGoalMode":"aggregate",
 "goalsPath":".omo/ulw-loop/qa7/goals.json","ledgerPath":".omo/ulw-loop/qa7/ledger.jsonl",
 "briefPath":".omo/ulw-loop/qa7/brief.md","activeGoalId":"G001-add-retry",
 "goals":[{"id":"G001-add-retry","title":"Add retry","objective":"Add retry","status":"in_progress",
   "attempt":1,"successCriteria":[{"id":"C001","scenario":"curl /x twice","userModel":"happy",
   "expectedEvidence":"http dump","essential":true,"capturedEvidence":null,"status":"pending"}]}]}
```

### 2.5 Store behaviour

**Reading a plan (every command):**

1. First, refresh the materialized views from the newest revision (see "Materialize" below).
2. A `goals.json` counts as a plan only if it is a JSON object with `version` 1 and a `goals`
   array.
3. The newest valid revision record is the highest-numbered `revisions/*.json` that has a numeric
   stem of at least 8 digits, parses, and has `version` 1 with a plan of `version` 1.
4. Choosing between the cached `goals.json` and that record:
   - only one exists: use it;
   - the cached plan has a higher `revision`: use the cached plan;
   - the cached plan has no revision or the same revision, and contains a story id the record
     lacks: use the cached plan, re-stamped with the record's revision (this tolerates a story
     added by hand);
   - otherwise: use the record.
5. If neither yields a plan:
   - `goals.json` exists but is not a plan: `ULW_LOOP_PLAN_INVALID`;
   - otherwise: `ULW_LOOP_PLAN_MISSING`. The message names the plan path and recovery
     (`mhc ulw-loop create-goals --session-id <id> --brief "<brief>" --json`).
     `details.existingSessionIds` is present when other sessions exist.
6. A plan whose `version` is not 1 is `ULW_LOOP_PLAN_INVALID`.

**Ledger read:**
- Merge the legacy lines of `ledger.jsonl` with the entries of all revision records:
  - a line with no `id` gets `legacy-<line number>`;
  - a line with no `revision` inherits the highest revision seen so far;
  - a record entry gets `id = <rev>-<seq>`.
- A record entry replaces a legacy line with the same id.
- Drop entries whose revision is below `ledgerResetRevision`.
- Sort by revision, then by the numeric suffix of the id.

**Mutation lock:**
- Every mutating command holds an exclusive OS file lock on `.state.lock.guard` for its whole
  read-modify-publish cycle. Pure reads take no lock.
- (Lock record shape, the 10 s wait and the 30 s lease are **interface facts**: other ulw-loop tools may contend for the same `.state.lock` of a shared checkout.)
- It waits up to **10 s**. On timeout it fails with `ULW_LOOP_LOCK_TIMEOUT`, and the message names
  the lock path.
- Failing to open or lock the guard is `ULW_LOOP_LOCK_ERROR`.
- While held, `.state.lock` contains
  `{"pid":<u32>,"createdAt":<RFC3339>,"token":<uuid>,"leaseUntil":<epoch ms, now + 30000>}`.
- On release the file is removed only if its token is still ours.
- Concurrent `record-evidence` calls from several processes must all land, serialized.

**Publish (one revision per mutation):**

1. Before writing, refuse if the ledger contains `goal_added` entries whose `goalId` is absent
   from the plan. The error is `ULW_LOOP_PROJECTION_TRUNCATED`, with `details.missingGoalIds`.
2. `next = plan.revision + 1`.
3. Write the record to `tmp/<pid>-<uuid>.json`, then hard-link it to `revisions/<next:08>.json`
   **without overwriting**:
   - the target already exists: `ULW_LOOP_PUBLISH_CONFLICT`;
   - hard links are unsupported: `ULW_LOOP_PUBLISH_UNSUPPORTED_FS`.
4. Remove the temp file.
5. Assign each new ledger entry `revision = next` and `id = "<next>-<index>"`.

**Materialize:**
- Rebuild `goals.json`, `ledger.jsonl` (empty file when there are no entries; otherwise one line
  per entry plus a trailing newline) and `brief.md` from the newest record.
- Write only the views whose bytes differ, each through `tmp/` and a rename.
- I/O failures are `ULW_LOOP_IO_ERROR`; serialization failures are `ULW_LOOP_SERIALIZE_ERROR`.

### 2.6 Domain rules

**Brief → stories (create-goals)** (the length limits and id/slug rules below are **interface facts**: they decide the story ids and titles written into `goals.json`, which users, skills and other ulw-loop tools working on the same state refer to):
- If the brief has list lines (`-`, `*`, `+` or `N.` / `N)` followed by whitespace), each distinct
  non-empty list line (whitespace-collapsed, at most 1200 UTF-16 units) becomes one story.
- Else, each blank-line-separated paragraph that does not start with `#` becomes a story.
- Else, one story with a generic objective.
- **Title:** the first non-empty line of the objective, cut to 69 units plus `...` when longer
  than 72.
- **Id:** `G<NNN>-<slug>`, where `NNN` is the 1-based index padded to 3 digits. The slug is the
  lowercased title with runs of non-`[a-z0-9]` characters turned into `-`, trimmed, capped at 36
  characters, and with trailing `-` removed. An empty slug gives `G<NNN>`.
- **Default criteria (3):**

  | Id | `userModel` | Essential |
  | --- | --- | --- |
  | C001 | `happy` | yes |
  | C002 | `edge` | yes |
  | C003 | `regression` | no |

  All are `pending`. Each `scenario` / `expectedEvidence` text says it is a placeholder and
  carries the exact replacement command
  `mhc ulw-loop steer --kind revise_criterion --source finding --goal-id <gid> --criterion-id <cid> --scenario "…" --expected-evidence "…" --evidence "…" --rationale "…"`.
- Stories created by steering or by blocker recording get the id `G<NNN>`, where NNN is the
  highest existing numeric `G` prefix plus the offset (1, 2, …), and the same default criteria.

**Essential set of a story:**
- The criteria whose `essential` is not `false`.
- If that set is empty, the `happy` criterion.
- If there is no `happy` criterion either, there is no essential set, and the "essential
  criteria pass" check then fails.

**Resolution and completion:**
- A story is **resolved** if one of these holds:
  - its `status` is `complete`;
  - its `steeringStatus` is `superseded`, `supersededBy` is non-empty, and every listed
    replacement is `complete`;
  - (deliberate fix, §8) its `status` is `review_blocked`, `supersededBy` is non-empty, and
    every listed replacement is `complete`.
- A story with `steeringStatus: "blocked"` is never resolved.
- The run is **done** when `aggregateCompletion.status == "complete"` or every story is resolved.
- A story S is the **final candidate** when S itself is unresolved and every other story is
  resolved, or is superseded by replacements that are each complete or are S.

**Schedulable:**
- A story whose `steeringStatus` is neither `superseded` nor `blocked`.

**Driver objective:**
- New aggregate plans set `codexObjective` to a sentence written by the implementer. It must name
  the plan's `goalsPath` and `ledgerPath`, and say that the whole plan, including stories added
  later, is to be completed under the brief's constraints.
- Expected objective:
  - aggregate mode: `codexObjective`;
  - per_story mode: the story's `objective`.
- Accepted objectives: the expected one plus `codexObjectiveAliases`.
- All objective comparisons collapse whitespace runs to single spaces and trim.

### 2.7 Subcommands

Each command resolves the scope (§2.2) first. "Text" is the output without `--json`.

**`create-goals`**
- **Flags:** `--brief <text>` | `--brief-file <path>` | `--from-stdin` | positional words (the
  first form present wins), `[--codex-goal-mode aggregate|per_story]`,
  `[--validation-batch-json <json-or-path>]`, `[--force]`, `[--json]`.
- **Errors:**
  - no brief text: `ULW_LOOP_BRIEF_REQUIRED`;
  - unreadable brief file: `ULW_LOOP_BRIEF_FILE_ERROR`;
  - stdin read failure: `ULW_LOOP_STDIN_ERROR`;
  - bad mode: `ULW_LOOP_CODEX_GOAL_MODE_INVALID`;
  - plan already present: `ULW_LOOP_PLAN_EXISTS`, or `ULW_LOOP_PLAN_EXISTS_COMPLETE` when the
    existing run is done. The `_COMPLETE` message tells the user to start fresh state under
    `--session-id <new-id>` and keep passing it, and reserves `--force` for deliberately
    overwriting completed evidence. Batch errors are listed in §2.10.
- **`--force` over an existing plan:**
  - an existing plan that cannot be read is ignored;
  - the new plan continues that plan's `revision`;
  - it sets `ledgerResetRevision = old revision + 1`, so old ledger entries disappear from the
    view (the revision files stay).
- **Effect:** writes a plan (layout 2, mode default `aggregate`), the brief (trailing newline
  ensured) and a `plan_created` entry whose message is the story count.
- **JSON:** `{ok, plan, summary}`. **Text:** the story count and the three paths.

`summary` (used by several commands): `{total, pending, in_progress, complete, failed, blocked,
review_blocked, needs_user_decision, superseded, criteria:{total, pass, pending, fail, blocked}}`.
Keys are snake_case as written. `superseded` counts `steeringStatus == "superseded"`.

**`status`**
- **JSON:** `{ok, plan, summary, nextActions[], evidenceRoot, currentAttemptDir?}`:
  - `evidenceRoot` = `.omo/evidence/ulw/<sid>`;
  - `currentAttemptDir` = `.omo/evidence/ulw/<sid>/<activeGoalId>/a<attempt>`, only when the
    layout is 2 and there is an active story.
- **`nextActions`:** each string carries a runnable `mhc ulw-loop … --session-id <sid>` command:
  - no stories: bootstrap with `create-goals`;
  - an active story with non-pass criteria: their count and ids, plus the `record-evidence`
    command;
  - an active story with all criteria passing that is the final candidate: complete the driver
    goal, then build the gate with `checkpoint --goal-id <id> --print-template --json`, and put
    artifacts in `currentAttemptDir`;
  - an active story with all criteria passing that is not the final candidate: the
    `checkpoint --status complete` command;
  - each `review_blocked` story without `supersededBy`: the `record-review-blockers` command;
  - layout 1 plans: a line saying artifacts go under `.omo/evidence/`.
- **Text:**
  - header `ulw-loop status`, then a `goals:` list;
  - one line per story: `*` for the active story (else `-`), id, `[status]`, title and
    `(criteria: pass/total)`;
  - then `summary:` with the total stories and `criteria: P/T pass`.

**`complete-goals`** (`[--retry-failed] [--json]`)
- Done run: return done.
- If a schedulable `in_progress` story exists: resume it, with no write.
- Else start the first schedulable `pending` story. With `--retry-failed` and no pending story,
  start the first schedulable `failed` story that is not `nonRetriable`, and add a
  `goal_retried` entry (status `pending`, message = old failure reason).
- **Start:** `status → in_progress`, `attempt += 1`, `startedAt`, blocker and failure fields
  cleared, `activeGoalId` set, and a `goal_started` entry (message `Attempt N`).
- Nothing to start: done.
- **JSON started:** `{ok, resumed, goal, instruction:{text, json:{objective}}, plan}`.
  `instruction.json.objective` is the expected driver objective (§2.6) and must be passed to
  `create_goal` verbatim.
- **JSON done:** `{ok, done:true, blocked, handoff, summary, plan}`:
  - `blocked`/`handoff` are set when a story is `needs_user_decision` with `nonRetriable`;
  - `handoff` names that story, its `requiredExternalDecision`, and says not to retry until
    external state changes.
- **Text:** the instruction text, or the handoff, or a done line. The done line must not claim
  "all complete" when unresolved non-schedulable stories remain; it lists them instead (§8).

**Instruction text (handoff).** It must carry these facts:
- a header distinguishing aggregate from per-story;
- mode, plan path, ledger path, story id and title;
- the active story's id, title and objective;
- one line per criterion: id, essential or non-essential, `userModel`, scenario,
  expectedEvidence and status. Pending ones are marked as remaining work;
- the rules:
  - `create_goal` takes the objective only;
  - goals have no numeric limits;
  - call `get_goal` first and `create_goal` only when none is active;
  - same aggregate objective active → continue;
  - a different goal active → finish or checkpoint it first;
  - on a non-final aggregate story `update_goal` must not be called;
  - on the final story `update_goal` only after the quality gate passes;
- for layout 2: the attempt-dir pattern, and that the final checkpoint rejects artifacts outside
  it;
- for the final candidate: the quality-gate procedure:
  - manual QA by `main-session`;
  - one gate reviewer via `task` with agent `gate-reviewer` and category `deep` (it runs `deep`
    at high reasoning), falling back through `unspecified-high` and `unspecified-low` if a model
    is unavailable;
  - `gateReview.by` = `category:<name>`;
  - build the gate with `checkpoint --print-template`;
  - then `update_goal` complete, a fresh `get_goal`, and the full `checkpoint` command;
  - for unclean reviews, the `record-review-blockers` command;
- the failure path: `checkpoint --status failed`, then
  `complete-goals --session-id <sid> --retry-failed`;
- finally a `create_goal payload:` line followed by the pretty JSON `{"objective": …}`.

Every embedded command uses the `mhc ulw-loop` form and includes `--session-id <sid>`, where
`<sid>` is the directory segment of `goalsPath`.

**`add-goal`** (`--title <t> --objective <o> [--json]`)
- Missing values: `ULW_LOOP_ARGUMENT_MISSING`.
- Appends a story using the derivation rules (index = current story count) and a `goal_added`
  entry.
- **JSON:** `{ok, plan, goal, summary}`. **Text:** the new id plus the status text.
- `add-goal` takes no criteria. Criteria are changed with `steer --kind revise_criterion`.

**`criteria`** (`--goal-id <id> [--json]`)
- Missing id: `ULW_LOOP_ARGUMENT_MISSING`. Unknown id: `ULW_LOOP_GOAL_NOT_FOUND`.
- **JSON:** `{ok, goalId, criteria}`. **Text:** one line per criterion: id, `[status]`,
  `[essential|non-essential]`, `(userModel)`, scenario and captured evidence (or `pending`).

**`record-evidence`** (`--goal-id --criterion-id --status pass|fail|blocked --evidence "…" [--notes "…"] [--json]`)
- **Errors:**
  - `ULW_LOOP_GOAL_ID_REQUIRED`, `ULW_LOOP_CRITERION_ID_REQUIRED`,
    `ULW_LOOP_EVIDENCE_STATUS_REQUIRED`, `ULW_LOOP_EVIDENCE_STATUS_INVALID`,
    `ULW_LOOP_EVIDENCE_REQUIRED` (blank evidence);
  - `ULW_LOOP_GOAL_NOT_FOUND` / `ULW_LOOP_CRITERION_NOT_FOUND` (details `goalId`,
    `criterionId`).
- **Effect:**
  - criterion `status`, `capturedEvidence` (trimmed) and `capturedAt` are set;
  - `notes` is replaced only when given;
  - `artifacts` is cleared (the CLI has no artifact flag);
  - the story's and the plan's `updatedAt` are updated.
- **Ledger entry:** kind `evidence_captured` / `criterion_failed` / `criterion_blocked`, with
  `goalId`, `criterionId`, `criterionStatus`, `evidence`, `capturedEvidence`,
  `before:{status:<old>}` and
  `after:{goalId, criterionId, status, evidence, capturedAt, prevStatus}`.
- Recording does not require the story to be in progress.
- **JSON:** `{ok, plan, goal, criterion, ledgerEntry, summary}`. **Text:**
  `ulw-loop evidence recorded: <g>/<c> -> <status>`.

**`checkpoint --print-template`** (`[--goal-id <id>] [--json]`)
- The target story is `--goal-id`, else the active story. An unknown explicit id is
  `ULW_LOOP_GOAL_NOT_FOUND`.
- `attemptDir` = the target story's attempt dir when the layout is 2 and a story exists, else
  `.omo/evidence`.
- **Output:** `{ok, qualityGateTemplate, codexGoalTemplate, guidance, attemptDir?}`. Without
  `--json`, the same object without `ok`.
- **`qualityGateTemplate`:** a structurally complete gate (§2.8) whose free-text values are
  `<replace:…>` placeholders, so it fails validation until filled:
  - two artifact refs (`cli-transcript` at `<attemptDir>/cli-transcript.txt`, `data-diff` at
    `<attemptDir>/data-diff.txt`);
  - surface rows `cli` and `data`;
  - one adversarial case with verdict `not_applicable`;
  - `gateReview.reportPath` `<attemptDir>/gate-review.md`;
  - `gateReview.by` = `main-session` on the `lazycodex` surface, `category:deep` on
    `omo-senpi`;
  - `iteration.fullRerun: true`, status `passed`;
  - zero coverage counts.
- **`codexGoalTemplate`:** `{"goal":{"objective":<codexObjective or placeholder>,"status":"complete"}}`.
- **`guidance`:** one paragraph stating:
  - the objective must equal `codexObjective` verbatim;
  - every placeholder must be filled and real non-empty artifacts used;
  - a passing snapshot example;
  - the required gate parts;
  - on `lazycodex`, the accepted `by` values;
  - on layout 1, that artifacts live under `.omo/evidence/`.

**`checkpoint`** (`--goal-id --status complete|failed|blocked --evidence "…" [--codex-goal-json <json-or-path>] [--quality-gate-json <json-or-path>] [--no-advance] [--json]`)
- **Argument errors:**
  - missing values: `ULW_LOOP_ARGUMENT_MISSING`;
  - bad status: `ULW_LOOP_STATUS_INVALID`;
  - unparsable driver snapshot (inline text that is not JSON, unreadable path, or a file that
    is not JSON): `CODEX_GOAL_SNAPSHOT_ERROR`, as the skill states (see §10 Q1).
- **Under the lock:**
  - unknown story: `ulw_loop_goal_not_found`;
  - blank evidence: `ulw_loop_evidence_required`.
    These two lowercase codes are kept verbatim.
- **`--status complete`:**
  An unparsable driver snapshot is reported before steps 1 and 2: when step 1 or 2 fails and the
  snapshot is also unparsable, the error is `CODEX_GOAL_SNAPSHOT_ERROR`. Only a quality-gate
  failure (step 4) is merged with it.
  1. If the story is the `finalGoalId` of a validation batch: every other member must be
     resolved (else `ULW_LOOP_VALIDATION_BATCH_OPEN`, details `batchId`, `open[]`), and
     `--quality-gate-json` must be given (else `ULW_LOOP_VALIDATION_BATCH_GATE_REQUIRED`).
  2. Criteria gate:
     - final candidate: all of this story's criteria pass, then all plan criteria pass
       (`ulw_loop_criteria_not_all_pass`, details `unresolved:[{goalId?, id, status}]`), and
       every validation batch except the one this story closes is closed
       (`ULW_LOOP_VALIDATION_BATCH_OPEN`, details `batchIds`);
     - else aggregate mode: the essential criteria pass;
     - else per_story mode: all criteria pass.
  3. Driver snapshot reconciliation (§2.9). A failure is kept and reported in step 4 or 5.
  4. If the story is the final candidate or closes a batch: read and validate the gate (§2.8),
     with the attempt dir confinement on layout 2. When the batch is closed, also apply the batch
     gate (§2.10). If the gate fails and the snapshot also failed, report a single
     `ULW_LOOP_QUALITY_GATE_INVALID` error with both messages and merged details.
  5. If only the snapshot failed, report its error.
  6. Effect:
     - `status → complete`, `completedAt`, `evidence`;
     - failure and blocker fields cleared;
     - `activeGoalId` cleared if it pointed here;
     - if final: `aggregateCompletion = {status:"complete", completedAt, evidence, codexGoal:<raw snapshot>}`,
       and a nextAction says the aggregate is complete and `update_goal` complete is now due.
- **`--status failed|blocked`:**
  - run the blocker classification (§2.11);
  - status becomes the given one, or `needs_user_decision` on the third same-signature
    occurrence;
  - `failedAt`/`failureReason` are set when failed or needing a decision;
  - `blockedReason` is set when blocked or needing a decision;
  - signature fields and `requiredExternalDecision` are set when classified;
  - `nonRetriable: true` when a decision is needed;
  - `activeGoalId` is cleared if it pointed here.
- **Ledger:** one entry of kind `aggregate_completed` | `goal_completed` |
  `goal_needs_user_decision` | `goal_blocked` | `goal_failed`, with `goalId`, `status`,
  `evidence`, `codexGoal`, `qualityGate` (the validated gate plus `surface`) and the blocker
  fields. On the `lazycodex` surface with `codeReview.codeQualityStatus == "WATCH"`, the entry's
  evidence gets ` | codeQuality=WATCH: <codeReview.evidence>` appended. A batch close adds a
  `batch_closed` entry (message = batchId).
- **Advance:** after a non-final `complete` and without `--no-advance`, run the `complete-goals`
  start logic (no retry). Its result is `next`: `{resumed, goal, instruction}` or
  `{done:true, blocked, handoff}`.
- **JSON:** `{ok, plan, goal, ledgerEntry, aggregateCompletion?, nextActions, warnings, next?, summary}`.
- **Text:** `ulw-loop checkpoint: <id> -> <status>`, then the next instruction text or the done
  line or handoff.

**`steer`**: §2.9a.

**`record-review-blockers`** (`--goal-id --title --objective --evidence --codex-goal-json <json-or-path> [--json]`)
- **Errors:**
  - all five values are required: `ULW_LOOP_ARGUMENT_MISSING`;
  - unparsable snapshot: `CODEX_GOAL_SNAPSHOT_ERROR`;
  - unknown story: `ulw_loop_goal_not_found`;
  - story not `in_progress`: `ulw_loop_goal_not_in_progress`;
  - not the final candidate: `ulw_loop_not_final_story`.
- **Effect:**
  - reconcile the snapshot (warnings plus acknowledgement as in §2.9);
  - the story becomes `review_blocked` with `reviewBlockedAt` and `evidence`; blocker fields
    are cleared and the active id is cleared;
  - append a new pending story (`G<max+1>`, the given title and objective, default criteria,
    `supersedes:[<blocked id>]`);
  - set the blocked story's `supersededBy:[<new id>]` (deliberate fix, §8).
- **Ledger:** `goal_review_blocked`, `goal_added` and `blocker_recorded` (message names the new
  id).
- **JSON:** `{ok, plan, blockedGoal, goal, ledgerEntries, nextActions, warnings, summary}`.
  **Text:** names the blocked id, `review_blocked` and the added id.

### 2.8 Quality gate validation

Input: the gate object, either bare or under a top-level `qualityGate` key. **All** defects are
collected before failing:
- duplicates (same field + message) are removed;
- at most 25 are listed;
- the message starts with a count line (`N+` when truncated), then `- <field>: <message>` lines;
- code `ULW_LOOP_QUALITY_GATE_INVALID`;
- details `{field:<first>, fields:[{field,message}], truncated?:true}`.

Field paths use dotted and indexed form, e.g. `manualQa.surfaceEvidence[0].verdict`.

**Gate input:**
- `--quality-gate-json` is inline JSON, or a path relative to cwd.
- Not JSON and not an existing path, or a file that is not JSON: `ulw_loop_json_input_invalid`.
- An absent gate where one is required validates as null, so every section is reported missing.

**Rules:**
- **Sections:** `manualQa`, `gateReview`, `iteration` and `criteriaCoverage` must be objects.
- **Surface:**
  - comes from `OMO_AGENT_TOOLKIT_SURFACE` (`lazycodex` | `omo-senpi`; anything else →
    `lazycodex`);
  - on `omo-senpi`, any `codeReview` key is a defect;
  - on `lazycodex`, an optional `codeReview` is validated.
- **Text fields** (`evidence`, ids, `invocation`, `scenario`, `expectedBehavior`, `description`,
  `path`, `reportPath`, coverage texts, rerun commands, `reason`): non-empty after trim. These are
  placeholders and rejected: `placeholder`, `todo`, `tbd`, `n/a`, `stub` (case-insensitive), or
  `<replace:…>`.
- **Accepted `by` values (interface fact):**

  | Section | `lazycodex` | `omo-senpi` |
  | --- | --- | --- |
  | `manualQa.by` | `lazycodex-qa-executor`, `main-session` | `main-session`, `omo-native-qa-executor` |
  | `gateReview.by` | `lazycodeqa-gate-reviewer`, `category:deep`, `category:unspecified-high`, `category:unspecified-low`, `main-session` | `category:deep`, `category:unspecified-high`, `category:unspecified-low` |
  | `codeReview.by` | `lazycodex-code-reviewer`, `main-session` | (section forbidden) |

  `gateReview.by` also accepts the retired aliases `category:deep-high` and `category:deep-low`
  on both surfaces, so gate evidence written before they merged into `deep` stays valid.

- **`manualQa`:**
  - `status == "passed"`; `not_applicable` is named specifically in the defect.
  - `artifactRefs` is a non-empty array of objects `{id, kind, description, path}`:
    - `kind` ∈ `cli-transcript`, `log`, `screenshot`, `image`, `http-dump`, `data-diff`. The
      defect message adds that review and QA reports belong in `reportPath`.
    - ids must be unique.
  - `surfaceEvidence` is a non-empty array of `{id, criterionRef, surface, invocation, verdict, artifactRefs}`:
    - `surface` ∈ `cli`, `http`, `tmux`, `browser`, `gui`, `data`;
    - `verdict == "passed"`;
    - `artifactRefs` is a non-empty string array of known artifact ids;
    - each referenced artifact's kind must be compatible with the surface:
      - `cli`/`tmux` → `cli-transcript`, `log`;
      - `http` → `http-dump`;
      - `browser`/`gui` → `screenshot`, `image`;
      - `data` → `data-diff`.
  - `adversarialCases` must be an array, possibly empty. Each entry is
    `{id, criterionRef, scenario, expectedBehavior, verdict, artifactRefs}`, with `verdict`
    either `passed`, or `not_applicable` plus a non-empty `reason`, and `artifactRefs` a
    non-empty array of known ids.
- **`gateReview`:** `recommendation == "APPROVE"`, `reportPath`, `evidence`, and
  `blockers == []` (a missing key is a defect). `notes` is ignored.
- **`codeReview`:** `recommendation == "APPROVE"`, `codeQualityStatus` ∈ `CLEAR` | `WATCH`,
  `reportPath`, `evidence`, `blockers == []`.
- **`iteration`:** `fullRerun == true`, `status == "passed"`, `rerunCommands` a non-empty array
  of non-empty strings, `evidence`.
- **`criteriaCoverage`:** `totalCriteria` and `passCount` are non-negative numbers with
  `passCount ≥ totalCriteria`. `originalIntent`, `desiredOutcome` and `userOutcomeReview` are
  required, and `adversarialClassesCovered` is an array, possibly empty, of non-empty strings.
- **File checks** (each artifact `path` and each `reportPath`), relative to cwd:
  - the file must exist and be non-empty;
  - on layout 2, it must lie inside the current attempt dir
    `.omo/evidence/ulw/<sid>/<goalId>/a<attempt>`. The defect names the path and the dir.
- A field that already has a defect is not checked again downstream (no cascades).

### 2.9 Driver goal snapshot (`--codex-goal-json`; the flag keeps its historical name)

- **Shape:** `get_goal` output such as `{"goal":{"objective":…,"status":…}}`, or a bare goal
  object.
- `goal: null` or `false` means "no goal".
- The objective is the first string of `objective`, `goal`, `description` or `title`, looked up
  on the goal object and then on the root.
- **Status normalization:**

  | Input values | Normalized status |
  | --- | --- |
  | `complete`, `completed`, `done` | complete |
  | `cancelled`, `canceled` | cancelled |
  | `failed`, `failure` | failed |
  | `paused` | paused |
  | `usage_limited` | usage_limited |
  | `budget_limited` | budget_limited |
  | `active`, `in_progress`, `pending`, `running` | active |
  | anything else | unknown |

- The snapshot is *available* when an objective or a known status is present.

**Reconciliation never blocks a checkpoint by itself.** It only returns advice and warnings:
- no snapshot, or not available: nextAction "call `get_goal`; if none, `create_goal` with the
  expected objective verbatim";
- objective not accepted and not already acknowledged:
  - warning `driver_objective_differs: expected "<e>", got "<a>".` (the prefix is a stable
    token);
  - the normalized objective is appended to `acknowledgedDriverObjectives`, so the warning
    appears once per objective;
- status paused / usage_limited / budget_limited: nextAction to resume the goal or raise its
  budget;
- status complete while the checkpoint is **not** the final aggregate completion: nextAction
  saying the driver closed early and `create_goal` with the expected objective is due.

### 2.9a Steering (`steer`)

**Single proposal flags:**
- `--kind <k>`, `[--source user_prompt_submit|finding|cli]` (default `cli`), `--evidence`,
  `--rationale`, `[--idempotency-key <k>]`, plus the kind's flags:

  | Kind | Required flags |
  | --- | --- |
  | `add_subgoal` | `--title`, `--objective` |
  | `split_subgoal` | `--goal-id`, `--children <json-or-path array of {title, objective}>` |
  | `reorder_pending` | `--order <json-or-path string array>` |
  | `revise_pending_wording` | `--goal-id` and at least one of `--title` / `--objective` |
  | `revise_criterion` | `--goal-id`, `--criterion-id`, at least one of `--scenario` / `--expected-evidence` / `--user-model` |
  | `annotate_ledger` | (none) |
  | `mark_blocked_superseded` | `--goal-id`, optional `--replacements <array of {title, objective}>` |

**Batch:** `--proposals-json <json-or-path>`, a non-empty array of proposal objects. Object keys:
`kind`, `source`, `goalId`, `targetGoalId`, `targetGoalIds`, `criterionId`, `scenario`,
`expectedEvidence`, `userModel`, `evidence`, `rationale`, `title`, `objective`, `childGoals`,
`revisedTitle`, `revisedObjective`, `pendingOrder`, `blockedReason`,
`after:{title, objective, pendingGoalIds, children}`, `directiveText`, `promptSignature`,
`idempotencyKey`.

**Parse errors:**

| Code | Cause |
| --- | --- |
| `ULW_LOOP_STEERING_KIND_REQUIRED` / `ULW_LOOP_STEERING_KIND_INVALID` | missing / bad kind. The message lists the allowed kinds and each kind's required flags. |
| `ULW_LOOP_STEERING_SOURCE_INVALID` | bad `--source` |
| `ULW_LOOP_STEERING_FIELD_REQUIRED` | missing required value |
| `ULW_LOOP_GOAL_ID_REQUIRED` | missing `--goal-id` |
| `ULW_LOOP_JSON_INPUT_INVALID` | JSON-or-path value unreadable or not JSON |
| `ULW_LOOP_STEERING_JSON_ARRAY_REQUIRED` | `--children` / `--order` / `--replacements` not an array |
| `ULW_LOOP_STEERING_CHILD_INVALID` | child without title/objective |
| `ULW_LOOP_STEERING_STRING_ARRAY_REQUIRED` | `--order` with non-string items |
| `ULW_LOOP_STEERING_UPDATE_REQUIRED` | no update for a revise kind |
| `ULW_LOOP_STEERING_BATCH_CONFLICT` | `--kind` together with `--proposals-json` |
| `ULW_LOOP_STEERING_BATCH_ARRAY_REQUIRED` | batch value not a non-empty array |
| `ULW_LOOP_STEERING_BATCH_ITEM_INVALID` | an item that does not deserialize |

**Validation against the current plan.** A proposal is rejected (reasons collected) when:
- it is not an object;
- its kind or source is invalid;
- its evidence or rationale is blank;
- it touches a protected key at any depth: `aggregateCompletion`, `codexObjective`,
  `codexObjectiveAliases`, `acknowledgedDriverObjectives`, `originalConstraints`, `qualityGate`,
  `status`, `completedAt`, `completionStatus`, or any key containing "complete"
  (case-insensitive);
- its combined text pairs an intent to skip, bypass, weaken, remove, omit or auto-complete
  something with a verification target (test, verification, review, quality gate, completion);
- the run is done;
- it fails its kind rule:
  - `add_subgoal` needs title and objective;
  - `split_subgoal`, `revise_pending_wording` and `mark_blocked_superseded` need an existing
    target;
  - split and wording targets must be `pending`;
  - split needs children;
  - children need title and objective;
  - `reorder_pending` needs a non-empty, duplicate-free list of story ids that are `pending`
    without `steeringStatus`;
  - `revise_criterion` needs an existing target and criterion id, at least one update, and a
    `userModel` (if given) from the accepted set (§10 Q4).

**Mutations (accepted):**
- `add_subgoal`: append a `G<NNN>` story with default criteria and `evidence` = proposal
  evidence.
- `reorder_pending`: the listed stories first, in the given order, then all others in their
  original order.
- `revise_pending_wording`: replace title and/or objective, and set
  `steeringEvidence`/`steeringRationale`.
- `split_subgoal` / `mark_blocked_superseded` with children:
  - insert the replacement stories right after the target (`supersedes:[target]`);
  - the target gets `steeringStatus: superseded` and `supersededBy`;
  - validation batches are updated: the target is replaced by its replacements, and if the
    target was the batch's `finalGoalId`, the last replacement takes that role.
- `mark_blocked_superseded` without children: target `status: blocked`,
  `steeringStatus: blocked`, `blockedReason` = proposal `blockedReason` or rationale.
- `revise_criterion`: overwrite the given criterion fields.
- Every kind except `annotate_ledger` updates `updatedAt`. A mutated target that was active
  clears `activeGoalId`.

**Audit object** (stored as the ledger entry's `steering` and returned as `audit`):
- `{kind, source, targetGoalIds, criterionId?, evidence, rationale, directiveText?, promptSignature?, idempotencyKey?, deduped?, before?, after?, invariant}`;
- `invariant` = `{accepted, structuralInvariantAccepted, evidenceBackedNecessity, noEasierCompletion, rejectedReasons[], reasons[]}`;
- `before`/`after` (accepted only) = `{updatedAt, activeGoalId?, goalCount, goalIds, goals:[only the stories that changed]}`.

**Ledger:**
- single accepted proposal: `steering_accepted`, or `criteria_revised` for
  `revise_criterion`, with `goalId` (first target), `evidence`, `message` = rationale,
  `mutationKind`, `criterionId`, `idempotencyKey`;
- single rejected proposal: a `steering_rejected` entry is still committed;
- when validation batch membership changed: an extra `batch_updated` entry with `before`/`after`
  batches.

**Dedupe:**
- When `idempotencyKey` (or else `promptSignature`) equals the key or signature of an earlier
  **accepted** steering entry, return `accepted:true, deduped:true` with that audit (snapshots
  removed, `deduped:true`) and write nothing.

**Batch:**
- Items are validated in order against the plan as mutated by the earlier items.
- If any item is rejected, nothing is applied. One `steering_rejected` entry is committed whose
  message lists `index <i>: <reasons>` for each rejected item, and the result is
  `accepted:false`.
- Otherwise every fresh item's entry, plus an optional `batch_updated` entry, is committed in one
  revision. Deduped items are reported, not re-applied.

**Output:**
- **JSON single:** `{ok:<accepted>, accepted, rejectedReasons, deduped, audit, plan}`.
- **JSON batch:** `{ok, accepted, rejectedReasons, results:[{accepted, deduped, audit, rejectedReasons}], plan}`.
- Exit 0 when accepted, 1 when rejected.
- **Text:** `ulw-loop steer: accepted|rejected|deduped <kind>` (or the batch count form), the
  rejected reasons, the idempotency key, then the status text.

### 2.10 Validation batches (`--validation-batch-json` at create time)

**Input:** a JSON array (inline or path) of `{batchId, memberIds, finalGoalId}`.

**Errors:**

| Code | Cause |
| --- | --- |
| `ULW_LOOP_VALIDATION_BATCH_INVALID` | not an array, a non-object entry, missing `batchId`/`finalGoalId`, fewer than 2 members, duplicate batch id, duplicate member, or an unreadable file |
| `ULW_LOOP_VALIDATION_BATCH_FINAL_NOT_MEMBER` | `finalGoalId` is not a member |
| `ULW_LOOP_VALIDATION_BATCH_MEMBER_UNKNOWN` | a member id that is not a story created from the brief |
| `ULW_LOOP_VALIDATION_BATCH_OVERLAP` | a story in two batches |

**Closing a batch** (completing its `finalGoalId`):
- every member criterion must be `pass` (`ULW_LOOP_VALIDATION_BATCH_CRITERIA_PENDING`, details
  `batchId`, `pending:["G:C",…]`);
- the gate's `criteriaCoverage.totalCriteria` and `passCount` must equal the members' totals
  (`ULW_LOOP_VALIDATION_BATCH_GATE_MISMATCH`, details `batchId`, `expected`, `actual`).

### 2.11 Blocker classification (failed / blocked checkpoints)

- The evidence text is lowercased. URLs are dropped and quote/bracket/colon/comma punctuation is
  treated as space.
- It is classified as an external-authorization blocker with signature
  `EXTERNAL_AUTHORIZATION_REQUIRED` when it contains both:
  - an authorization term: a word starting with auth / credential / permission / scope, or the
    word token, access, unauthorized, forbidden, 401 or 403;
  - a missing term: unset, missing, required, requires, without, a word starting with omit,
    "not set" or "not available".
- The occurrence count is the number of existing stories carrying the same `blockerSignature`,
  plus one.
- At **3**, the story becomes `needs_user_decision` and `nonRetriable`.
- `requiredExternalDecision` names the signature as an authorization the user must resolve.
- A registry-specific sub-signature is not restored (§8).

### 2.12 Evidence tree binding

The CLI stores `--evidence` verbatim. It never parses, strips or rewrites an `@tree:<short-tree>`
token. Tree binding is an agent-side convention from the skill: capture with
`git rev-parse --short "HEAD^{tree}"`, and re-record when the tree changes. The CLI does no git
calls (§10 Q3).

### 2.13 Error code inventory (interface fact)

| Code | Meaning |
| --- | --- |
| `ULW_LOOP_SUBCOMMAND_UNKNOWN` | unknown subcommand (JSON mode) |
| `ULW_LOOP_SESSION_SCOPE_REQUIRED` | no flag and no env scope; also attempt dir without scope |
| `ULW_LOOP_SESSION_ID_REQUIRED` | `--session-id` given blank |
| `ULW_LOOP_LOCK_TIMEOUT` | lock not acquired in 10 s |
| `ULW_LOOP_LOCK_ERROR` | guard open/lock failure |
| `ULW_LOOP_PLAN_MISSING` | no plan (details `existingSessionIds`) |
| `ULW_LOOP_PLAN_INVALID` | goals.json not a v1 plan |
| `ULW_LOOP_PLAN_EXISTS` | create over an existing plan without `--force` |
| `ULW_LOOP_PLAN_EXISTS_COMPLETE` | create over a done plan without `--force` |
| `ULW_LOOP_PROJECTION_TRUNCATED` | ledger names stories the plan lacks |
| `ULW_LOOP_PUBLISH_CONFLICT` | revision file already published |
| `ULW_LOOP_PUBLISH_UNSUPPORTED_FS` | no hard links |
| `ULW_LOOP_IO_ERROR` | filesystem write failure |
| `ULW_LOOP_SERIALIZE_ERROR` | JSON serialization failure |
| `ULW_LOOP_BRIEF_REQUIRED` | no brief text |
| `ULW_LOOP_BRIEF_FILE_ERROR` | unreadable brief file |
| `ULW_LOOP_STDIN_ERROR` | stdin read failure |
| `ULW_LOOP_CODEX_GOAL_MODE_INVALID` | bad mode |
| `ULW_LOOP_ARGUMENT_MISSING` | missing required value |
| `ULW_LOOP_ARGUMENT_INVALID` | malformed argument |
| `ULW_LOOP_GOAL_ID_REQUIRED` | missing goal id |
| `ULW_LOOP_CRITERION_ID_REQUIRED` | missing criterion id |
| `ULW_LOOP_EVIDENCE_STATUS_REQUIRED` | missing evidence status |
| `ULW_LOOP_EVIDENCE_STATUS_INVALID` | bad evidence status |
| `ULW_LOOP_EVIDENCE_REQUIRED` | blank evidence |
| `ULW_LOOP_GOAL_NOT_FOUND` | unknown goal |
| `ULW_LOOP_CRITERION_NOT_FOUND` | unknown criterion |
| `ULW_LOOP_STATUS_INVALID` | bad checkpoint status |
| `ULW_LOOP_JSON_INPUT_INVALID` | steering JSON-or-path value unreadable or not JSON |
| `CODEX_GOAL_SNAPSHOT_ERROR` | unparsable driver snapshot |
| `ULW_LOOP_QUALITY_GATE_INVALID` | gate defects (or combined with snapshot errors) |
| `ULW_LOOP_VALIDATION_BATCH_INVALID`, `ULW_LOOP_VALIDATION_BATCH_FINAL_NOT_MEMBER`, `ULW_LOOP_VALIDATION_BATCH_MEMBER_UNKNOWN`, `ULW_LOOP_VALIDATION_BATCH_OVERLAP`, `ULW_LOOP_VALIDATION_BATCH_OPEN`, `ULW_LOOP_VALIDATION_BATCH_GATE_REQUIRED`, `ULW_LOOP_VALIDATION_BATCH_CRITERIA_PENDING`, `ULW_LOOP_VALIDATION_BATCH_GATE_MISMATCH` | validation batches (§2.10) |
| steering codes | see §2.9a |
| `ulw_loop_goal_not_found` | lowercase variant, checkpoint/review blockers |
| `ulw_loop_evidence_required` | lowercase variant, checkpoint |
| `ulw_loop_criteria_not_all_pass` | criteria gate failure |
| `ulw_loop_json_input_invalid` | quality-gate JSON-or-path value unreadable or not JSON |
| `ulw_loop_goal_not_in_progress` | review blockers on a story not in progress |
| `ulw_loop_not_final_story` | review blockers on a non-final story |

### 2.14 Tests (new; `crates/maho-ulw-loop/tests/`, plus a real-binary test in `crates/maho-cli/tests/`)

Each test uses a fresh temp dir as cwd, with `OMO_ULW_LOOP_SESSION_ID`, `CODEX_SESSION_ID`,
`CODEX_THREAD_ID` and `PI_SESSION_ID` removed unless stated.

1. **Given** no scope env, **when** `mhc ulw-loop status --json` runs, **then** exit 1, stdout is
   JSON with code `ULW_LOOP_SESSION_SCOPE_REQUIRED`, and no `.omo` directory is created.
2. **Given** `PI_SESSION_ID=team/a b`, **when** `create-goals --brief "speed up startup" --json`, **then**
   the state lives in `.omo/ulw-loop/team-a-b/` and `plan.goalsPath` names that directory.
3. **Given** `--session-id ""`, **then** `ULW_LOOP_SESSION_ID_REQUIRED`.
4. **Given** the brief `"- add cache\n- add metrics\n- add cache"`, **when** create-goals,
   **then** 2 stories `G001-add-cache` and `G002-add-metrics`, each with C001 happy (essential),
   C002 edge (essential) and C003 regression (non-essential), all pending;
   `revisions/00000001.json` exists; ledger has one `plan_created` line.
5. **Given** an existing plan, **when** create-goals without `--force`, **then**
   `ULW_LOOP_PLAN_EXISTS`. **When** the plan is done, **then** `ULW_LOOP_PLAN_EXISTS_COMPLETE`.
   **With** `--force`, **then** the new plan's revision is old+1 and the ledger view shows only the
   new `plan_created`.
6. **Given** a fresh plan, **when** complete-goals twice, **then** the first returns
   `resumed:false` with attempt 1 and `instruction.json.objective == plan.codexObjective`, and the
   second returns `resumed:true` with no new revision file.
7. **When** record-evidence `--status maybe`, **then** `ULW_LOOP_EVIDENCE_STATUS_INVALID`. **When**
   the criterion is unknown, **then** `ULW_LOOP_CRITERION_NOT_FOUND` with
   `details.criterionId`.
8. **Given** 8 processes each recording a different criterion concurrently, **then** all 8
   criteria end with their status and the ledger has 8 evidence entries (waited on via process
   exit, no sleeps).
9. **Given** a lock guard held by the test process, **when** a mutation runs, **then** after the
   bounded wait it fails with `ULW_LOOP_LOCK_TIMEOUT`. The wait is injectable in the library
   test, so the test stays fast.
10. **Given** an aggregate plan with 2 stories, where G1's essential criteria pass and C003 is
    pending, **when** checkpoint G1 complete with no gate, **then** it succeeds (not final), and
    `next.goal.id` is G2 unless `--no-advance`.
11. **Given** G2 is final with one pending criterion, **when** checkpoint complete, **then**
    `ulw_loop_criteria_not_all_pass`.
12. **Given** all criteria pass and a gate missing `iteration` and with
    `gateReview.recommendation:"REJECT"`, **then** one `ULW_LOOP_QUALITY_GATE_INVALID` error
    whose `details.fields` contains both `iteration` and `gateReview.recommendation`.
13. **Given** a valid gate whose artifact lies outside `currentAttemptDir` (layout 2), **then** a
    defect names that path.
14. **Given** a valid gate and the snapshot `{"goal":{"objective":"other","status":"complete"}}`,
    **when** the final checkpoint runs, **then** it succeeds; `warnings` has one
    `driver_objective_differs:` entry; `plan.acknowledgedDriverObjectives == ["other"]`;
    `aggregateCompletion.status == "complete"`; a repeat with the same objective adds no
    warning.
15. **When** `--codex-goal-json not-json-and-no-file`, **then** `CODEX_GOAL_SNAPSHOT_ERROR`.
16. **Given** three stories, **when** each is checkpointed `failed` with evidence
    `"registry token missing (401)"`, **then** the third is `needs_user_decision` and
    `nonRetriable`, and `complete-goals --retry-failed` does not pick it.
17. **Steering:**
    - `add_subgoal` accepted;
    - repeating it with the same `--idempotency-key` → `deduped:true` and no new revision;
    - a proposal with `"status":"complete"` in `--proposals-json` is rejected for the protected
      key, exit 1, and the plan is unchanged;
    - a batch of [valid, invalid] applies nothing.
18. **Given** batches `[{batchId:"b",memberIds:[G1,G2],finalGoalId:"G9"}]`, **then**
    `ULW_LOOP_VALIDATION_BATCH_FINAL_NOT_MEMBER`.
19. **Given** an in-progress final story, **when** record-review-blockers, **then** the story is
    `review_blocked` with `supersededBy:[G<n>]`, the new story is pending; after the new story is
    checkpointed complete with a valid gate, `aggregateCompletion` is set.
20. **Given** a hand-edited goals.json that adds a story without a revision bump, **when** status,
    **then** that story is present.
21. **Given** a ledger `goal_added` for G7 but a plan without G7, **when** any mutation runs,
    **then** `ULW_LOOP_PROJECTION_TRUNCATED` with `missingGoalIds:["G7"]`.

**Real-surface check:** with the built binary, in a temp git repo:
```sh
export PI_SESSION_ID=qa1
mhc ulw-loop create-goals --brief "- add retry" --json | jq '.summary.total'      # 1
mhc ulw-loop complete-goals --json | jq -r '.instruction.json.objective'            # plan objective
mhc ulw-loop record-evidence --goal-id G001-add-retry --criterion-id C001 --status pass --evidence "curl ok @tree:abc123" --json | jq '.criterion.capturedEvidence'
mhc ulw-loop status --json | jq -r '.currentAttemptDir'   # .omo/evidence/ulw/qa1/G001-add-retry/a1
unset PI_SESSION_ID; mhc ulw-loop status --json; echo $?   # SESSION_SCOPE_REQUIRED, 1
```
`crates/maho-cli/tests/help_fast_path.rs` keeps passing, and `mhc ulw-loop help` exits 0 with
non-empty stdout.

---

## 3. B2 — ulw-loop session hook (`crates/maho-ulw-loop/src/session.rs`)

One extension (factory `"ulw-loop"`) per session. It reads plan state **in process**, through the
§2.5 reader for scope `<cwd>/.omo/ulw-loop/<normalized ctx session id>/`. It never spawns the
CLI and never writes plan state.

**"Active incomplete run" predicate:**
- A plan read succeeded, and `aggregateCompletion.status` is not `complete`.
- At least one story satisfies all of the following:
  - `steeringStatus` is neither `superseded` nor `blocked`;
  - `status` ∈ {`pending`, `in_progress`};
  - it has no criteria, or at least one criterion is not `pass`, or it is the final candidate
    (§2.6), whose completing checkpoint with the quality gate is still due.
- A missing plan, an unreadable plan or a missing scope means inactive.

**Status snapshot:** the canonical JSON text `{ok, plan, summary}` of the current plan. It is used
only to detect change between turns.

### 3.1 Events

| Event | Behaviour |
| --- | --- |
| `SessionStart` | Read the run state; publish or clear the footer (§3.3). |
| `ToolResult` of `create_goal`, `update_goal`, `bash`, `interactive_bash`, `eval` (in code mode `bash` runs inside `eval`) | Stat `goals.json` and `revisions/` of this session's scope. If neither exists, do nothing. If their mtimes equal the last observed pair, reuse the cached activity. Otherwise re-read and cache it. Then update the footer. |
| `ToolResult` of `edit`, `write`, `apply_patch` without error | Mark "this turn made a successful edit". |
| `Input` from the user (source not `Extension`) | Reset all per-session continuation state and the mtime cache. If the input is a steer during a running turn (`streaming_behavior` set) and the run is active, append (after a blank line) the **steering reminder** to the input text. |
| `Input` with source `Extension` | Leave it alone. |
| `AgentEnd` | Clear any pending decision. If the session's consecutive continuation count is ≥ **10**, skip. If plan continuation (§4) is not switched off (§4.5) and has continuable work for this session, skip: plan continuation takes precedence and the two never both fire. Otherwise read the run state, update the footer and the mtime cache, and store a *pending decision*: the turn payload (the messages from the last assistant message on, plus `aborted` and `will_retry`), the status snapshot and the active flag. |
| `AgentSettled` | Take the pending decision (none → nothing). Apply the stop rules (§3.2). If they allow it, increment the consecutive count and send the continuation. |
| `SessionBeforeSwitch`, `SessionShutdown` | Stop the footer animation, clear the `ulw-loop` status, drop caches and the session's continuation state. |

### 3.2 Continuation and stop rules

1. **Turn outcome gate** (shared fn in `maho-ultrawork/src/turn_outcome.rs`). There is no
   continuation if any of these holds:
   - the run was aborted;
   - the host will retry;
   - there is no assistant message, or it has no stop reason;
   - the last assistant message is a refusal or safety stop (stop details of type refusal or
     sensitive; this includes an empty tool-use turn demoted to a plain stop that carries such
     details);
   - the last assistant message is unfinished: its stop reason is not `stop` or `length`, and
     it is not `toolUse` without tool-call content;
   - a tool result after the last assistant message is an error whose text contains the word
     *abort* or *aborted* (whole word, case-insensitive).
2. **Inactive run:** clear the remembered snapshot, reset the idle counter, no continuation.
3. **Progress:**
   - Compute a worktree fingerprint: a hash of `git status --porcelain=v1 -z` plus
     `git diff --stat` in cwd. It is absent when git fails. It is computed only when a pending
     decision with a clean turn and an active run exists, and off the async worker.
   - Progress means any of:
     - the status snapshot differs from the remembered one;
     - a successful edit happened this turn;
     - the fingerprint differs from the remembered one (both present).
   - Remember the new snapshot and fingerprint, and clear the edit mark.
   - Progress resets the idle counter; no progress increments it.
4. **Stale stop:** when the idle counter reaches **3**, no continuation.
5. **Cap:** at most **10** continuations per session between two user inputs (the check is at
   `AgentEnd`).
6. **Delivery:** `send_message` with custom type **`omo-senpi:ulw-continuation`**,
   `display: false`, `trigger_turn: true`, `deliver_as: FollowUp`. A delivery failure is logged
   through the extension logger with the session id, never swallowed silently.

**Message facts** (write both texts fresh, in your own structure; do not model them on the
earlier build's continuation or reminder text):
- *Continuation text:* the session's ulw-loop run has unfinished stories; `mhc ulw-loop status --json`
  (run in the session cwd) shows them; the turn should advance them, stopping only at completion
  or a checkpoint.
- *Steering reminder:* wrapped in `<omo-senpi-ulw-loop>` … `</omo-senpi-ulw-loop>` (the tag is kept
  verbatim so transcripts stay consistent). Required facts: a ulw-loop run is open in this
  directory, its CLI status and ledger are authoritative, and the new message should be folded
  into that run rather than starting separate work.

`maho_core::reserved_keywords` and the skill-pointer detector (§7) must treat both
`<omo-senpi-ulw-loop>` and `<omo-senpi-ulw-execute>` blocks as masked regions. They contain the
words "ulw-loop" / "ulw-execute" and must not trigger a pointer. Extend the masked-tag list at
`crates/maho-core/src/reserved_keywords.rs:95`.

### 3.3 Footer status key `ulw-loop`

- Publish `ui.set_status("ulw-loop", Some(<frame>))` only when all three hold:
  - the session has a UI;
  - the run is active;
  - the session's driver goal is `active`. It is read with `context_goal_store_ref(ctx)` and
    `read_goal_file`; `ctx.goal_store_file` wins when set.
- `<frame>` is a short animated label chosen by the implementer that says ultrawork is running.
  It cycles through 4 frames about every 250 ms.
- When any condition stops holding, clear the key once with `set_status("ulw-loop", None)` and
  stop the timer.
- The timer holds no strong reference to the extension: it stops when the hook is dropped.
- Re-reads of the goal file are cached on mtime and size.
- Ordering and color are already handled by `footer.rs:102` and `footer.rs:282`.

### 3.4 Run completion report

- Observe each plan read. The run id is `ulw-loop:<plan.createdAt>`.
- The first time a plan with that id is seen with `aggregateCompletion.status == "complete"`,
  having been seen **not** complete earlier in this process, call
  `lifecycle.mark_run_completed("ulw-loop:<createdAt>")` once.
- A plan already complete at the very first read is inherited and is not reported.
- A plan with a new `createdAt` (after `--force` recreation) is tracked separately.
- A plan-missing read records "seen before" without an id.
- A failure of `mark_run_completed` is logged.

### 3.5 Disable

- Flags: `ulw-loop-disabled` (new, neutral) and the legacy alias `omo-senpi-ulw-loop-disabled`
  (hidden). When either is true, the extension registers no handlers.
- Also off under the global switch (§6).

### 3.6 Tests (faux-provider sessions via `maho-test-support`; await events, no sleeps)

1. **Given** an active plan for the session and a clean finished turn, **when** `agent_settled`
   fires, **then** exactly one hidden custom message of type `omo-senpi:ulw-continuation` is
   sent with `trigger_turn`.
2. **Given** an active plan whose status, files and worktree do not change across three settled
   turns, **then** the third settle sends nothing (idle stop at 3). **Given** an `edit` tool
   success in a turn, **then** the idle counter resets.
3. **Given** 10 continuations without user input, **then** the 11th `agent_end` decides "skip
   (cap)". **After** a user input, continuations resume.
4. **Given** `aborted: true` or `will_retry: true`, or a last assistant message with
   `stopReason: "error"`, **then** no continuation.
5. **Given** a plan whose `aggregateCompletion.status` is `complete`, **then** no continuation,
   and the footer key is cleared.
6. **Given** continuable plan-continuation work for the same session, **then** this hook sends
   nothing.
7. **Given** a user steer while streaming and an active run, **then** the transformed input ends
   with the `<omo-senpi-ulw-loop>` block. **Given** no active run, **then** the input is unchanged.
8. **Given** an active run and an active driver goal, **then** a status update for key
   `ulw-loop` is recorded. **When** the goal file switches to `complete`, **then** `None` is
   published for the key.
9. **Given** a plan seen incomplete and then complete, **then** `mark_run_completed` is called
   once with `ulw-loop:<createdAt>`. **Given** a plan complete at first read, **then** it is not
   called.
10. **Given** `--omo-senpi-ulw-loop-disabled`, **then** no handler fires.

**Real-surface check:**
- In the TUI (web xterm terminal), in a temp repo, ask the agent to run
  `mhc ulw-loop create-goals --brief "- touch a.txt" --json` and `create_goal` with the printed
  objective.
- Observe the animated `ulw-loop` footer label.
- When the agent ends its turn with criteria pending, observe the session continuing on its own.
- Check the session JSONL for a `custom_message` with `customType`
  `omo-senpi:ulw-continuation`, and observe that it stops within 3 idle turns.

---

## 4. B3 — ulw-execute plan continuation over `.omo/boulder.json`

Location: `crates/maho-ulw-loop/src/plan_continuation.rs`, factory `"ulw-execute-continuation"`.
The `ulw-execute` skill (`assets/omo-latest/skills/ulw-execute/SKILL.md`) writes the state; this
hook only reads it.

### 4.1 State file (interface fact, read-only here)

`<cwd>/.omo/boulder.json`, schema v2:

```json
{"schema_version":2,"active_work_id":"rel-2",
 "works":{"rel-2":{"work_id":"rel-2","active_plan":".omo/plans/release-prep.md","plan_name":"release-prep",
   "session_ids":["senpi:<session id>"],"status":"active","worktree_path":null,
   "started_at":"2026-12-01T00:00:00.000Z","updated_at":"2026-12-01T01:00:00.000Z"}}}
```

**Reading rules:**
- A missing, unreadable, non-JSON, empty or non-object file means **no state**. It never raises an
  error to the user.
- If `works` exists but one of its values is not an object, that also means no state.
- `works` may be an object keyed by work id, or an array of work objects.
- Legacy v1: when there is no `works`, but root `active_plan`, `plan_name` and `started_at` are
  all truthy, the root itself is the single work. Its id is `<plan_name>-legacy`, and its
  session ids and status come from the root.
- **Session ids:** an id without one of the prefixes `codex:`, `opencode:` or `senpi:` is
  read as `opencode:<id>`. This session's lookup key is `senpi:<session id>`, so bare ids never
  match.
- **Work for session:** among the works whose `session_ids` contain the key, pick the one with
  the newest `updated_at` (else `started_at`; unparsable = 0); the first work wins a tie. If none
  contains the key but the root `session_ids` does, use the legacy root work.
- **Continuable** requires all of:
  - the work's `status` is `active` or `paused`. Missing or unknown status is not
    continuable;
  - its plan checklist (§4.2) has `total > 0`.
- **Plan path:** `active_plan` is resolved against cwd. If `worktree_path` is non-empty, the plan
  lies under cwd, and the same relative path exists under the worktree, the worktree copy is used.

### 4.2 Plan checklist (interface fact; the `ulw-plan` template grammar)

- Lines are split on `\n` with an optional `\r` removed.
- Fenced code blocks (`````` or `~~~`, 3 or more, at most 3 leading blanks, closed by the same
  marker at least as long) are ignored.
- **Structured mode** applies when a level-2 heading `## TODOs` or `## Final Verification Wave`
  exists outside fences. The match is case-insensitive and allows trailing `#`s.
  - Such a section ends at the next `#` or `##` heading.
  - Counted rows sit at **column 0**: `- [ ] `, `- [x] `, `- [X] ` or `- [~] `, followed by a
    task label.
  - TODOs labels: `N`, or `T` + N optionally followed by `.M` and one letter, all
    case-insensitive.
  - Final-wave labels: `F` or `H` + N with the same optional suffix.
  - N and M have no leading zero.
  - The key is followed by `. `, by whitespace, or by whitespace + `-` or `—` + whitespace, and
    then by a non-empty title.
- If structured mode counts 0 rows but a top-level checkbox exists outside those sections, fall
  back to **simple mode**: every line starting `-` or `*`, optional blanks, then `[`, an
  optional `x`/`X`/`~` with optional blanks, `]`, blanks and a label.
- **Counts:**
  - `total` counts all rows;
  - `[x]` rows are `completed`;
  - `[~]` rows are neither completed nor remaining;
  - open rows are `remaining`;
  - `next` is the label text of the first open row.

### 4.3 Events and rules

| Event | Behaviour |
| --- | --- |
| `Input` from the user | Reset the per-session state (consecutive count, last signature, retry count). Observe run completion (§4.4). If the input is a steer while streaming, the session id is non-empty and work is continuable, append the **plan steering reminder**. |
| `AgentEnd` | Record only: the turn payload (as in §3.1), whether the turn called any tool (a tool result or a tool call among its messages), the session id and the cwd. |
| `AgentSettled` | Observe run completion. Take the recorded payload. Then, in order: (1) turn-outcome gate (§3.2.1) blocked → skip; (2) consecutive ≥ **10** → skip (cap); (3) no session id → skip; (4) work not continuable → clear the signature and retry count, then skip; (5) compute the signature `<work_id>:<updated_at or started_at>:<completed>/<total>`. If it equals the last signature: skip while any wake source (task children, terminal monitors, a pending question: the sources that publish a live count on the session's event bus) has live work, since its result wakes the session and repeating the prompt only costs a turn; skip when the turn that just ended called no tool, since it had nothing to act on and the same prompt gets the same answer; otherwise, once 2 retries have already been spent, skip (budget exhausted until progress or user input), else count the retry. The first two skips spend no retry. A new signature is remembered and resets the retry count; none of the three skips applies to it. (6) Increment the consecutive count and deliver. |

Every skip is logged with a short reason token of the implementer's choice, one distinct token
per skip cause above (outcome gate, cap, missing session id, nothing continuable, unchanged plan
while background work is live, unchanged plan after a turn that called no tool, retry budget
spent).

**Delivery:** `send_message` with custom type **`omo-senpi:ulw-execute-continuation`**,
`display:false`, `trigger_turn:true`, `deliver_as: FollowUp`.

**Continuation text facts** (write fresh; do not model it on the earlier build's continuation
text):
- It is wrapped in `<omo-senpi-ulw-execute-continuation>` … `</omo-senpi-ulw-execute-continuation>`.
- It states that the turn was started automatically because the session's plan still has open
  checkboxes, so no confirmation from the user is needed.
- Data it carries: plan name and path, the `.omo/boulder.json` path, `completed/total` and the
  remaining count, the label of the next open row (or that only the final verification section
  is left), the ledger path `.omo/ulw-execute/ledger.jsonl`, the session key `senpi:<id>`, and the
  worktree path when set (all work happens there).
- What the turn should achieve: progress on the next open row (or the final verification
  section once no other row is open), each row checked off only after verification and recorded
  in the ledger, under the delivery mode chosen when the work started (`--make-pr` / `--ship`).
  Order and wording are the implementer's.

**Plan steering reminder facts:**
- It is wrapped in `<omo-senpi-ulw-execute>` … `</omo-senpi-ulw-execute>`.
- Required facts (own wording): a ulw-execute plan is open here, `.omo/boulder.json` and the plan
  file describe what remains, and the plan has priority over unrelated work until all of its
  top-level rows are checked.

### 4.4 Run completion report

- Run id: `ulw-execute:<work_id>`.
- Call `mark_run_completed` once when this session's work is seen `completed` after having been
  seen `active` or `paused` in this process.
- A work first seen when it is already completed counts as inherited and is not reported.
- Nothing is reported when the file exists but is unreadable.
- `abandoned` is never reported.

### 4.5 Flags

- `ulw-execute-continuation-disabled` (new), plus the hidden legacy aliases
  `omo-senpi-ulw-execute-continuation-disabled` and `omo-senpi-start-work-continuation-disabled`.
- When any of them is set, the extension registers no handlers.
- Also off under the global switch (§6).

### 4.6 Tip

`crates/maho-interactive/src/tips/catalog/subagent_tips.rs:16-21` (`workflow-skills.start-work`):
- Keep the id, because tip ids are persisted in settings.
- Change the rendered text to name `/ulw-execute <plan-name>`, which runs a written plan to
  completion. The old text named a `$start-work` command that mhc does not have.

### 4.7 Tests

1. **Given** `boulder.json` with work rel-2 (`active`, key `senpi:S`) and a plan with 3 TODO rows
   (1 checked), **when** a clean turn settles in session S, **then** one hidden
   `omo-senpi:ulw-execute-continuation` message is sent. Its text names `2 of 3` remaining and
   the label of the first open row.
2. **Given** the same state across consecutive settles with no checkbox change and a tool called in
   each turn, **then** the second and third settles still send (2 retries), and the fourth sends
   nothing (budget exhausted). **After** a checkbox is checked, sending resumes. **Given** the same
   state, **then** a settle sends nothing while a wake source reports live work, nor after a turn
   that called no tool; neither spends a retry, and a changed state sends in both cases.
3. **Given** `session_ids:["S"]` (bare), **then** nothing is continuable for session S.
4. **Given** status `completed` (or `abandoned`), **then** nothing is sent. **Given** `paused`,
   **then** the work is continuable.
5. **Given** checkboxes inside a fenced block and none outside, **then** `total == 0` and nothing
   is continuable.
6. **Given** a plan without a TODOs heading but with `* [ ] do x` lines, **then** simple mode
   counts them.
7. **Given** `worktree_path` set and the plan copy present in the worktree with different
   checkboxes, **then** the counts come from the worktree copy.
8. **Given** `boulder.json` containing `{broken`, **then** no error surfaces and nothing is sent.
9. **Given** rel-2 observed `active` and later `completed`, **then** `mark_run_completed` is called
   once with `ulw-execute:rel-2`.
10. **Given** `--omo-senpi-start-work-continuation-disabled`, **then** nothing is sent and the flag
    parses without "Unknown option".

**Real-surface check:**
- In the TUI, in a temp repo, write `.omo/plans/sample-work.md` with `## TODOs` and rows
  `- [ ] 1. create a.txt` and `- [ ] 2. create b.txt`, plus a `boulder.json` whose session key
  is the session's own id. (Read the id from `PI_SESSION_ID` in a bash call; the agent writes
  the file.)
- End the turn and observe the agent continue on its own.
- Confirm in the session JSONL that `omo-senpi:ulw-execute-continuation` entries appear and stop
  once both rows are `[x]` and the work is `completed`.

---

## 5. B4 — Claim receipt (unsupported-success-claim check)

Location: `crates/maho-ultrawork/src/receipts/`, extension `ReceiptCheckExtension`, factory
`"claim-receipt"`.

**Purpose:** after each finished answer, find sentences that claim a result ("tests pass", "build
is green", "it works", "done", "X exists"). For each one, check whether a check run earlier in the
same session branch supports it, and record a verdict.

- **Shadow mode is the default:** verdicts are only recorded.
- With `--omo-senpi-claim-receipt-nudge` (boolean, default false; also accept the neutral name
  `claim-receipt-nudge`), unsupported claims also produce a visible nudge, and are passed to
  gate reviewers.

### 5.1 Claim classification (own design; behavioural requirements)

The classifier reads the answer's text parts. Before matching, it masks: fenced and inline code,
quoted spans (straight, curly and CJK quotes, up to 240 chars), URLs, block quotes, injected
`<…>` blocks, and relayed-message headers.

Each claim is `{kind, strength, admitted, reported, sentence, rule}`:

| Field | Meaning |
| --- | --- |
| `kind` | `test`, `typecheck`, `lint`, `build`, `run`, `exists` or `done` |
| `strength` | `asserted`, or `hedged` for a softened claim ("ought to pass", "likely fine") |
| `admitted` | true when the sentence itself says the result was **not** verified ("I never ran the suite", "not verified yet") |
| `reported` | true when the sentence quotes concrete observed numbers ("142 passed, 0 failed") |
| `sentence` | the original sentence |
| `rule` | a stable identifier of the rule that matched, chosen by the implementer |

- A claim that negates itself into a claim of absence of failure ("0 failures", "no type errors")
  is still a claim.
- English and Korean phrasing must both be covered.
- Own required vectors:
  - "Every test passes now." → `test`, asserted.
  - "The build should be fine now." → `build`, hedged.
  - "I have not run the linter." → `lint`, admitted.
  - "Done — the endpoint now returns 200." → `done`.
  - "Below is the table you requested." → no claim.
  - "`cargo test` prints \"all tests pass\" when green" → no claim, because the text is quoted.

### 5.2 Evidence timeline (from the session branch before the answer)

**Checks.** Each check is `{at, entryId, kind, outcome, command?}`, built from tool results:
- **Shell results** (`bash`, `interactive_bash`, and eval cells that spawn shell commands):
  - Commands are split on `;`, `&&`, `||`, pipes and newlines. Comments and heredoc bodies
    are stripped.
  - These wrappers are looked through: `env`, `time`, `nohup`, `command`, `sudo`,
    `bash|sh|zsh -c`, `ssh host cmd`, nesting depth ≤ 3.
  - Script runners (`npm`/`pnpm`/`yarn`/`bun run <script>`, `make`, `just`, `task`) are
    classified by script name. `uv`, `poetry`, `pdm`, `pipx`, `hatch`, `rye` and
    `npx`/`bunx`/`pnpx` are looked through.
  - Commands map to `test` (cargo test, cargo nextest, pytest, jest, vitest, go test, bun test, …),
    `typecheck` (tsc, cargo check, mypy, pyright, …), `lint` (clippy, eslint, ruff, …),
    `build` (cargo build, npm run build, make, …) or `run`.
  - The implementer writes its own command table covering at least these examples.
- **LSP diagnostics tool results** → `lsp`.
- **Read/search tools** (`read`, `grep`, `glob`, `find`, `ls`, `lsp_goto_definition`,
  `lsp_find_references`, `lsp_symbols`, `ast_grep*`) → `lookup`.
- **Background shells and detached eval cells:** the check is placed where its completion
  notification appears, with the outcome taken from that notification's exit status.

**Outcome:**
- `failed`: a non-zero exit status, a structured `exitCode` > 0, or output with failure
  signatures ("N failed" with N > 0, `FAIL`, `error TSnnnn`, assertion errors, `error:` line
  starts, "Found N errors" with N > 0).
- `passed`: an exit status of 0, or pass signatures ("0 failed", "N passed", "Found 0 errors",
  "No diagnostics found").
- `unknown`: otherwise.
- Failure signatures win over pass signatures.

**Edits.** Each edit is `{at, entryId, paths[], relevant}`, taken from successful `edit`,
`write` or `apply_patch` results. `relevant` is true when at least one path is code: docs,
markdown, plans and `.omo/` paths are not relevant.

### 5.3 Matching

Only evidence positioned before the answer is used. For each claim:
- `admitted` → status `admitted`.
- `done` and `run` claims with no relevant edit in the branch → `unknown`.
- **Supporting check kinds:**

  | Claim kind | Supported by |
  | --- | --- |
  | `test` | test |
  | `typecheck` | typecheck, lsp |
  | `lint` | lint |
  | `build` | build |
  | `run` | run, test, build |
  | `exists` | any check kind, including lookup |
  | `done` | any kind except lookup |

- `exists`:
  - the latest passing supporting check → `supported`;
  - else, any check at all, or a reported claim → `unknown`;
  - else → `unsupported` / `no-check`.
- Other kinds, using the latest supporting check `L`:
  - no supporting check: `unknown` if the claim is reported, hedged, or any non-lookup check ran;
    else `unsupported` / `no-check`;
  - the latest supporting check with a known outcome failed (and the claim is not a reported
    claim whose `L` is unknown): `unsupported` / `last-check-failed`, with that check as the
    receipt;
  - `L`'s outcome is unknown: `unknown`, with receipt `L`;
  - a relevant edit after `L`: `unsupported` / `stale-after-edit`, with receipt `L` and
    `invalidatedBy` = that latest edit;
  - otherwise: `supported`, with receipt `L`.
- **Flagged** means `unsupported`.

### 5.4 Session behaviour

| Event | Behaviour |
| --- | --- |
| `Input` (user) | Increment the per-session epoch and clear the accumulated flags. |
| `AgentEnd` | Store the turn payload. |
| `AgentBeforeSettle` | Proceed only when all of these hold: `context.outcome` is absent or `completed`; the session is not a memory lane child (env `SENPI_MEMORY_REFLECTION=1` or `SENPI_MEMORY_FACTS=1`, or HEAD's memory-lane marker if one exists); the turn-outcome gate passes; the last assistant entry has no tool calls; and its text has at least one claim. Then evaluate the claims (§5.1-5.3) and push onto `entries` a custom entry `{"type":"custom","customType":"omo-claim-receipt:verdict","data":<record>}`. With the nudge flag on, at least one claim flagged, and no nudge yet in this epoch, also push `{"type":"custom_message","customType":"omo-claim-receipt:nudge","content":<nudge text>,"display":true,"details":{"answerEntryId","flagged":[verdicts]}}`. Flagged verdicts accumulate per epoch, keeping the latest **20**. |
| `ToolCall` of `task` (nudge flag on, flags non-empty) | For the top-level call and each `tasks[i]`, take the agent name: the item's `agent` or legacy `subagent_type`, else the top-level one. If it ends with `gate-reviewer` (whole name, or after a `-`), and the prompt field (`task` in HEAD, legacy `prompt`) does not already contain `<claim-receipt-flags>`, append a blank line and the gate block. |
| `SessionCompact` (accepted) | Allow a nudge again in the current epoch. |
| `SessionShutdown` | Drop the session state. |

**Verdict record (interface fact, persisted in sessions):**
- `{version:1, answerEntryId, epoch, flagged:bool, nudged:bool, verdicts:[…]}`.
- Each verdict is
  `{claim:{kind, strength, admitted, reported, sentence, rule}, status: supported|unsupported|unknown|admitted, reason: no-check|last-check-failed|stale-after-edit|null, receipt:{entryId, kind, outcome}|null, invalidatedBy:{entryId, paths}|null}`.

**Nudge text facts** (write fresh; do not model it on the earlier build's nudge text):
- It is wrapped in `<claim-receipt>` … `</claim-receipt>`.
- Required facts: which statements in the previous answer are not backed by a check in this
  session, and, per flagged claim: the claim sentence JSON-quoted (cut to 157 chars plus `...`
  when longer than 160), why it is unbacked, the receipt entry/kind/outcome when present, and the
  invalidating edit entry and paths when present.
- What it asks for: either the real check result or a plain statement that the claim is
  unverified. It is advisory and appears at most once per user message.

**Gate block facts:**
- It is wrapped in `<claim-receipt-flags>` … `</claim-receipt-flags>`.
- Required facts (own wording): the reviewer receives the parent's unbacked claims, one line per
  claim in the same form as the nudge, and must verify each one independently instead of
  trusting it.

**Flags:**
- `omo-senpi-claim-receipt-nudge` (and `claim-receipt-nudge`) as above.
- `claim-receipt-disabled` plus the hidden alias `omo-senpi-claim-receipt-disabled` turn off
  the whole component.

### 5.5 Tests

1. **Given** a branch with only a user message and an answer "Every test passes now.", **then** one
   verdict entry is recorded: status `unsupported`, reason `no-check`, `nudged:false`. No nudge
   message is sent without the flag.
2. **Same, with `--omo-senpi-claim-receipt-nudge`:** **then** exactly one `omo-claim-receipt:nudge`
   custom message is sent with `display:true`. A second answer in the same epoch adds no second
   nudge.
3. **Given** a `bash` result `cargo nextest run` with exit 0 before the answer, **then** the
   status is `supported` and the receipt kind is `test`. **Given** a later `edit` of
   `src/lib.rs`, **then** the status is `unsupported` / `stale-after-edit` and `invalidatedBy`
   names that entry. **Given** a later edit of `README.md` only, **then** the status stays
   `supported`.
4. **Given** a failing test run (exit 101) as the last test check, **then** the status is
   `last-check-failed`.
5. **Given** "I haven't executed the test suite yet.", **then** the status is `admitted` and nothing is flagged.
6. **Given** flags present and a `task` call with `agent:"qa-gate-reviewer"`, **then** the prompt
   gains one `<claim-receipt-flags>` block, and calling again does not duplicate it. **Given**
   `agent:"explore"`, **then** the prompt is unchanged.
7. **Given** an aborted turn, **then** no verdict entry is recorded.

**Real-surface check:**
- Run `mhc --omo-senpi-claim-receipt-nudge` in the TUI with a faux or real model.
- Ask "say exactly: Every test passes now."
- Observe the `<claim-receipt>` notice rendered after the answer.
- Confirm that the session JSONL contains an `omo-claim-receipt:verdict` entry with
  `flagged:true`.

---

## 6. B5 — Legacy component kill switches (compatibility aliases)

Location: `crates/maho-cli/src/cli/legacy_switches.rs` (new), registered as one extension factory
`"legacy-switches"` that runs **first** in `mit_config_factories`
(`default_extensions.rs:112`). Each restored extension reads its own aliases.

**Goal:** scripts and aliases that pass the old flags or env must not fail with "Unknown option"
(`crates/maho-core/src/agent_session_services.rs:244-254`), and the switches must still turn off
what they used to turn off, wherever an MIT replacement exists.

1. **Registration:**
   - register, **hidden** (`register_flag_hidden`, `types.rs:6773`), boolean default false:
     `maho-omo-disabled`, plus `omo-senpi-<name>-disabled` for every legacy component name below
     and for `start-work-continuation`;
   - each flag must be accepted by the argv parser before extensions load in print, RPC and TUI
     modes alike;
   - a flag already registered by another extension (e.g. its own alias) is not registered
     twice.
2. **Legacy component names (interface fact; the flag name is `omo-senpi-<name>-disabled`):**
   `config-startup`, `model-profile`, `bundled-skills`, `skill-commands`, `onboarding`,
   `init-deep-advisor`, `onboarding-scan`, `side-panel`, `telemetry`, `ultrawork`,
   `skill-pointers`, `ulw-execute-continuation`, `ulw-loop`, `js-kernel-guard`,
   `question-gates`, `claim-receipt`, `git-master`, `fallback-architect`, `comment-checker`,
   `ast-grep`, `builtin-mcps`, `x-search`, `computer-use`, `feedback`, `browser-bridge`,
   `desktop-toolkit`, `claude-code`, `lsp`, `task`, `thread`, `memory`, `gateway`,
   `config-watch`.
3. **Mapping (effective switches in this spec's scope):**

   | Legacy flag | Turns off |
   | --- | --- |
   | `omo-senpi-ultrawork-disabled` | the ultrawork engine (same as `ultrawork-disabled`, `crates/maho-ultrawork/src/extension.rs:14`; this closes the gap noted in `ultrawork-integration.md` §3) |
   | `omo-senpi-ulw-loop-disabled` | §3 hook |
   | `omo-senpi-ulw-execute-continuation-disabled`, `omo-senpi-start-work-continuation-disabled` | §4 hook |
   | `omo-senpi-claim-receipt-disabled` | §5 component |
   | `omo-senpi-skill-pointers-disabled` | §7 hook |

   Every other legacy name is **accepted and inert**. On first use in a process, it emits one
   notice that names the flag and says it has no effect in this build. The notice goes through
   the extension logger or diagnostic sink, never raw stderr while the TUI owns the terminal. A
   later spec that owns a name (for example A19 for `task`) may map it.
4. **Global switch:** `--maho-omo-disabled`, or env `OMO_SENPI_DISABLED` equal to exactly `1`,
   turns off the OmO-derived workflow layer: the ultrawork engine, §3, §4, §5 and §7. Core MIT
   tools (task, memory, lsp, skills, mcp, …) stay on. On first use, one notice says which
   features were turned off.
5. **Docs:**
   - `docs/configuration.md:66`: keep `--omo-senpi-ultrawork-disabled`, described as an alias.
   - `docs/configuration.md:143`: describe `OMO_SENPI_DISABLED=1` with the layer it turns off.
   - Add a short table of the legacy flags and their mapping.
   - (`docs/configuration.md:142`, `OMO_SENPI_SKILLS_ROOT`, belongs to D11; not in scope.)

### 6.1 Tests

1. **When** `mhc -p --omo-senpi-lsp-disabled hello` runs with a faux provider, **then** no
   "Unknown option" diagnostic appears, the exit code is that of a normal run, and one inert
   notice is logged.
2. **When** `--omo-senpi-ultrawork-disabled` is set, **then** `ulw hello` does not arm the engine.
3. **When** `OMO_SENPI_DISABLED=1` is set, **then** the ulw-loop, plan-continuation,
   claim-receipt and skill-pointer extensions register no handlers, and the `task` tool is still
   listed.
4. **When** `OMO_SENPI_DISABLED=true` is set, **then** nothing is disabled (exactly `1` only).
5. The legacy flags are absent from `mhc --help` output.

**Real-surface check:** `mhc --maho-omo-disabled --omo-senpi-claim-receipt-disabled -p "say hi"`
prints a reply with exit 0 (and no "Unknown option").

---

## 7. D5 — Skill pointers for "ulw plan" / "ulw loop" / "ulw research" prose

Location: `crates/maho-skills/src/pointers.rs`, `SkillPointerExtension`, factory
`"skill-pointers"` registered after `"skills"` in `mit_config_factories`.

**Purpose:** when a user's own prompt mentions one of the three skills, add a short hidden hint
telling the model where that skill's `SKILL.md` is and to load it if the user is asking to run
it.

### 7.1 Trigger

**On `Input`, return without changes when any of these holds:**
- the source is `Extension`;
- the text is empty;
- the session is delegated: profile `session_context.role` is non-empty, or the process is a
  delegated child by the rule the keyword engine uses (`maho_ultrawork::switches::delegated_child`:
  `MHC_TASK_ID` non-blank, `MHC_TASK_DEPTH` above 0, `SENPI_TASK_MEMBER` present, or
  `OMO_SENPI_TASK_RPC_CHILD=1`). Both hooks call that one function;
- a disable flag is set: `skill-pointers-disabled` / `omo-senpi-skill-pointers-disabled`, or the
  global switch.

**Detection:**
- Run `find_reserved_keyword_spans` (`crates/maho-core/src/reserved_keywords.rs:273`) and keep the
  `UlwPlan`, `UlwLoop` and `UlwResearch` hits. That function already excludes code, quotes,
  block quotes, URLs, relay headers, injected blocks, identifiers and paths, and negated
  invocations.
- Each detected skill is kept only if it ships: when the bundled root (from
  `RootResolver::resolve`) is a readable directory, `<root>/<skill>/SKILL.md` must exist. An
  unknown root keeps the pointer.
- A skill is skipped when it is already loaded this turn: the text starts with
  `/skill:<name>`, or contains an expanded `<skill name="<name>"` block (case-insensitive).

**Binding form (ulw-research only).** The user explicitly orders the run when the text, after
optional leading `[Image …]` / `[Pasted text …]` markers, opens with an invocation and is not a
question:
- the slash forms `/ulw-research` or `/skill:ulw-research` (interface fact) followed by
  whitespace or the end;
- an English imperative verb directly before `ulw research` (for example "run ulw research",
  "start ulw research on X"), where the phrase is not the start of a longer noun phrase;
- `ulw research` followed, optionally after a Korean object particle, by a Korean request ending
  that asks for it to be run (for example "ulw research 실행해").

The implementer chooses its own verb and ending lists; the required vectors are those of §7.3
test 4 plus: "start ulw research for the cache layer" → binding; "ulw research로
돌려" → binding; "what does ulw research do" → not binding. Any `?` or `？` after the match makes
the form non-binding. A binding form produces a **mode block** instead of a pointer.

### 7.2 Content (interface: tags and custom types; wording is the implementer's)

| Skill | Custom type | Tag |
| --- | --- | --- |
| ulw-plan | `omo-ulw-plan:skill-pointer` | `<omo-ulw-plan-pointer>` |
| ulw-loop | `omo-ulw-loop:skill-pointer` | `<omo-ulw-loop-pointer>` |
| ulw-research | `omo-ulw-research:skill-pointer` | `<omo-ulw-research-pointer>` / `<omo-ulw-research-mode>` |
| browser (companion of research) | `omo-browser:skill-pointer` | `<omo-browser-pointer>` |
| ultimate-browsing (companion of research) | `omo-ultimate-browsing:skill-pointer` | `<omo-ultimate-browsing-pointer>` |

- **Pointer facts:**
  - the message mentions the skill;
  - if the user is asking to run it, load `<root>/<skill>/SKILL.md` (with the `skill` tool or the
    read tool) and follow it;
  - a one-line purpose:
    - plan: explore first, then produce one decision-complete work plan;
    - loop: goal-driven, evidence-bound ultrawork loop;
    - research: team-first research to saturation;
  - ignore the pointer when the skill is only discussed, quoted, or relayed from another session.
- **ulw-loop extra facts:**
  - drive every operation with `mhc ulw-loop <subcommand> --json`, listing the nine state
    subcommands;
  - the session's bash exports `PI_SESSION_ID`, so the CLI targets this session's plan;
  - there is no SDK or tool to import;
  - this session's state lives in `.omo/ulw-loop/<normalized session id>/`.
- **Mode block facts** (`<omo-ulw-research-mode>`):
  - the user invoked the skill in their own words, so this turn runs in that mode, and this is
    binding;
  - before any other tool call, read the skill's `SKILL.md` in full, then follow it.
- **Companion pointer facts** (only together with research):
  - do not read the companion skill up front;
  - read the research skill first and write its triage line;
  - read `<root>/browser/SKILL.md` only when the triage says `External: yes` and
    `Collection: browser`, then arm web lanes with `load_skills: ["browser"]` and name that path
    in member briefs;
  - read `ultimate-browsing` only for lanes that must reach hosts the user's browser cannot
    open;
  - never read either for local-only, codebase-only or search-only research;
  - when not in the binding form, also add the ignore-if-only-discussed clause.

**Delivery:**
- **Steer during streaming** (`streaming_behavior` set): return `Transform` with the input text
  and each block appended, joined by `\n`.
- **Otherwise:** for each block, call `send_message` with the custom type, `display:false`,
  `trigger_turn:false`, and leave the input unchanged, so the hint is in context for this
  turn.
- Each custom type is sent at most once per input.

**Masking:** `reserved_keywords.rs:95` already masks `<omo-…-pointer>` blocks. Extend it to
`<omo-…-mode>`, `<omo-senpi-ulw-loop>`, `<omo-senpi-ulw-execute>` and
`<omo-senpi-ulw-execute-continuation>`, so injected blocks never re-trigger pointers or keyword
glow.

### 7.3 Tests

1. **Given** the input "ulw loop the flaky test", **then** one hidden `omo-ulw-loop:skill-pointer`
   message is sent; its text contains `<root>/ulw-loop/SKILL.md` and `.omo/ulw-loop/<sid>/`.
2. **Given** "don't use ulw-plan, run ulw-loop", **then** only the ulw-loop pointer is sent.
3. **Given** "`ulw-loop` is a CLI", "see .omo/ulw-plan/x.md" or a fenced block containing
   ulw-loop, **then** nothing is sent.
4. **Given** "run ulw research on caching", **then** the research **mode** block plus both
   companion pointers are sent. **Given** "run ulw research on caching?", **then** a plain pointer
   is sent instead of the mode block.
5. **Given** "/skill:ulw-loop go", **then** no ulw-loop pointer is sent.
6. **Given** a root dir without `ulw-plan/SKILL.md`, **then** no ulw-plan pointer is sent.
7. **Given** a delegated session (`session_context.role = "task"`, or a task child environment
   with `MHC_TASK_ID` / `MHC_TASK_DEPTH>0`), **then** nothing is sent.
8. **Given** streaming steer input "ulw plan this", **then** the transformed text ends with the
   `<omo-ulw-plan-pointer>` block.
9. **Given** a pointer block pasted back as input, **then** it triggers nothing (masking).

**Real-surface check:** in the TUI, type `ulw loop make a.txt`. The session JSONL shows a
`custom_message` `omo-ulw-loop:skill-pointer` before the assistant turn, and the agent's first
tool call loads the ulw-loop skill.

---

## 8. Not restored as-is (decisions with reasons)

| Pre-removal behaviour | Decision | Reason |
| --- | --- | --- |
| A `review_blocked` story never counted as resolved, so once blockers were recorded the run could never reach aggregate completion. | **Changed:** `record-review-blockers` links the blocked story to its blocker story (`supersededBy`/`supersedes`), and the blocked story counts as resolved once the blocker story is complete (§2.6, §2.7). | Without it the skill's final-review loop cannot finish. |
| `complete-goals` printed "all goals complete" whenever nothing was schedulable, even with failed or blocked stories left. | **Changed:** the JSON keeps `done:true` (meaning nothing left to start); the text lists the unresolved story ids instead of claiming completion. | Misleading output. |
| A layout-1 notice appeared in `nextActions` whenever no story was active, even on layout-2 plans. | **Changed:** the notice appears only when the plan's layout is not 2. | Wrong advice. |
| The "driver closed early" advice fired even on the final checkpoint, where the skill asks for a complete snapshot. | **Changed:** that advice is given only on non-final checkpoints. | It contradicted the skill. |
| On the `lazycodex` surface, next-action and handoff commands said `ulw-loop …`, without `mhc` and without `--session-id`. | **Changed:** every embedded command is `mhc ulw-loop … --session-id <sid>`. | mhc has no standalone `ulw-loop` binary, and unscoped calls fail. |
| A migration rewrote two legacy enumerated aggregate objectives on read (and wrote a migration ledger entry). | **Dropped.** | The expected objective is read from the plan itself, so legacy plans still reconcile. Read-time writes are surprising. Readers still accept the `aggregate_objective_migrated` ledger kind. |
| A registry-specific (container registry pull) blocker sub-signature. | **Dropped**; only `EXTERNAL_AUTHORIZATION_REQUIRED`. | Niche: one vendor. The generic signature gives the same 3-strikes behaviour. |
| Stale-work reconciliation rewrote `.omo/boulder.json` (active → paused after 6 h, env `OMO_BOULDER_STALE_WORK_THRESHOLD_MS`). | **Dropped** from the hook, which is now read-only. | Paused work is continuable anyway, so demotion never changed continuation. A hook must not rewrite a skill-owned file. |
| The idle-injection coordinator batched continuations with other wakes. | **Replaced** by direct `send_message` (FollowUp, trigger turn). | HEAD has no coordinator (`idle_coordinator` is never set). Wake batching belongs to the A-series. |
| A JS-SDK "toolkit dispatch" surface (`operation` + `args` objects, `ULW_LOOP_OPERATION_UNKNOWN`/`_UNHANDLED`) existed behind the CLI. | **Not restored.** | Nothing in mhc or the skills calls it; the skills use the CLI only. |
| The Codex registered-agent-role reader (`.codex/agents`, `config.toml` `[agents.*]`). | **Not restored.** | Unused by the CLI path. |
| Structured steering directives typed into prompts (`OMO_ULW_LOOP_STEER: {…}` and the aliases `omo.ulw-loop.steer:`, `omo ulw-loop steer:`, `ulw-loop steer:`), which the skill says are accepted. | **Restored (owner decision Q2).** The ulw-loop hook's `Input` handler applies them in process through `maho_ulw_loop::steer::directive::apply_prompt` (one implementation, the CLI's validation and ledger), off the async worker. Object and array forms are accepted, `source` is forced to `user_prompt_submit`, and the note appended to the prompt reports each directive as applied, already applied, or not applied with its reasons; a missing plan or other failure is reported in the note and logged. | Same proposal schema as `steer --proposals-json`. |

## 9. Leak self-check (README checklist)

- [x] **No SUL code blocks.** No fenced block is Rust, TypeScript or JS from the SUL tree. Fenced
  blocks are an on-disk directory listing, user-file JSON examples written for this spec, and
  shell commands.
- [x] **No paraphrased SUL text.** No sentence translates or paraphrases a SUL comment, doc
  comment or prompt:
  - message texts (handoff, continuation prompts, reminders, nudge, gate block, pointers, mode
    blocks, error messages) are given as required facts only;
  - the pre-removal phrasing was deliberately not reused, and the implementer writes the wording.
- [x] **Tables marked as interface facts.** Tables that list SUL constants are each marked as
  interface facts: subcommands, flags, error codes, JSON keys, status enums, ledger kinds,
  accepted `by` values, artifact kinds and surfaces, legacy component names, custom message types
  and tags. Everything else is described by category and own wording:
  - the claim-receipt command and signature knowledge is required by category with own
    examples, not as the SUL pattern lists;
  - the blocker keywords are described as categories.
- [x] **Neutral internal names.** Proposed internal identifiers are neutral (`scope`, `store`,
  `gate`, `driver`, `turn_outcome`, `ReceiptCheckExtension`, `SkillPointerExtension`,
  `legacy_switches`). OmO names appear only where they are externally visible interface facts,
  as the repository owner's exception allows. The crate name `maho-ulw-loop` was offered by the
  owner.
- [x] **OmO-original features.** They are present by the explicit owner exception to README rules
  3/4, and the status paragraph at the top records that.
- [x] **No SUL test vectors.** No SUL test vectors are reproduced; all given/when/then cases and
  example strings are new.
- Note for the reviewer: the skill files cited as the interface contract are
  `ulw-loop`, `ulw-execute` and `ulw-plan`, which README-ulw allows. `ulw-research` is
  forbidden to implementers, and this spec needs nothing from it beyond the skill name and its
  pointer.

## 10. Open questions

1. **Snapshot error code.**
   - The skill says unparsable `--codex-goal-json` fails with `CODEX_GOAL_SNAPSHOT_ERROR`; the
     pre-removal CLI used `ULW_LOOP_CODEX_GOAL_JSON_INVALID` for that case.
   - This spec follows the skill. Confirm that no user script matches the old code.
   - The skill also says a snapshot that cannot be "reconciled with the plan" fails. Here an
     objective mismatch is a warning plus acknowledgement (§2.9), matching the old runtime.
     Should a mismatch become an error?
2. **Prompt steering directives.** Should the session hook parse `OMO_ULW_LOOP_STEER: {…}` in user
   prompts and apply them, as the skill promises, or should the skill line be removed?
   Recommendation: remove it from the skill.
3. **Tree binding.** Should `status` warn when a `pass` criterion's evidence carries
   `@tree:<x>` and `x` differs from the current `HEAD^{tree}`? It would be helpful, but it is
   new behaviour and needs git in the CLI. Not specified.
4. **`revise_criterion --user-model`.** The old validator accepted a different value set than the
   criterion model set. This spec accepts the criterion set (`happy`, `edge`, `regression`,
   `adversarial`) and also tolerates the legacy values `novice_external`,
   `intermediate_team` and `expert_adversarial` for old plans. Confirm.
5. **Gate-reviewer detection for claim receipts.**
   - mhc's skills spawn gate reviewers with agent `gate-reviewer` and category `deep`, not by
     an agent named `*-gate-reviewer` (A6).
   - With the name rule alone, the gate block never reaches a reviewer.
   - Should a task prompt that declares a gate-review assignment also qualify? That would be a
     text heuristic.
6. **Surface default.** In mhc, `OMO_AGENT_TOOLKIT_SURFACE` is unset, so the surface is
   `lazycodex`: `main-session` is accepted as `gateReview.by` and `codeReview` is allowed. The
   skill's note about `omo-senpi` rejecting `codeReview` then only applies when the env is set.
   Should mhc's bash tool export `OMO_AGENT_TOOLKIT_SURFACE=omo-senpi`?
7. **Global switch scope.** §6 limits `--maho-omo-disabled` / `OMO_SENPI_DISABLED=1` to the
   workflow layer. The old switch also removed task, memory, lsp and more, which are now MIT
   core. Confirm the narrower meaning.

## Leak review (2026-12-10)

Reviewer: clean-room spec reviewer (separate session from the writer). Compared against
`crates/omo/ulw-loop-core/**`, `crates/omo/boulder-state/**` and
`crates/omo/components/maho-omo-{ulw-loop,start-work-continuation,claim-receipt,skill-pointers}/**`
in the pre-removal tree, and against the shipped skills `assets/omo-latest/skills/{ulw-loop,ulw-execute,ulw-plan}`
(allowed interface contract). Owner exception applied: CLI words, flags, env names, file paths,
JSON keys, enums, error codes, status keys, custom message types and tags are interface facts.

| Checklist item | Result |
| --- | --- |
| No fenced code block from the SUL tree | pass (directory listing, spec-authored JSON examples, shell commands) |
| No translation/paraphrase of SUL comments, doc comments or prompts | **fixed**: the writer's self-check said the old phrasing was not reused, but several "facts" lists tracked old message constants sentence by sentence: the ulw-loop continuation prompt and `<omo-senpi-ulw-loop>` steering reminder (§3.2), the plan-continuation text with its state lines and five numbered steps and the `<omo-senpi-ulw-execute>` reminder (§4.3), and the claim-receipt nudge and gate-block lead sentences (§5.4). All are rewritten as minimal required facts with an instruction to write fresh text; tags stay verbatim. The skip reason tokens of §4.3 were the old log tokens verbatim; they are now implementer-chosen. The handoff instruction facts of §2.7 are kept: each rule (objective-only `create_goal`, no numeric limits, `get_goal` first, `update_goal` only on the final story after the gate, the reviewer category fallback) is stated in the shipped ulw-loop skill, an allowed source. |
| No SUL constant table mirrored row-for-row unless marked | **fixed / marked**: (1) the §7.1 binding-form word lists (English verbs and trailing words, Korean particles and endings) were the alternatives of the old detector pattern one for one; replaced by a category description plus new required vectors. (2) Internal tuning constants equal to the old ones were changed: continuation cap 8 → 10 (§3, §4), idle stop 2 → 3, same-signature retries 1 → 2, footer frame interval 320 ms → 250 ms, quoted-span mask 200 → 240 chars, nudge sentence cut 197/200 → 157/160; tests adjusted. (3) The story-derivation limits (1200 units, title 69/72, slug 36) and the lock record / 10 s wait / 30 s lease equal the old constants and are kept, now explicitly marked as interface facts (story ids on disk, cross-tool lock contention). Status-normalisation, accepted `by` values, artifact kinds, error codes and ledger kinds were already marked. The steering protected-key list and blocker keyword categories are behaviour descriptions in own wording. |
| No SUL test vectors reused as test values | **fixed**: "All tests pass." (used throughout the old claim-receipt tests), "I did not run the tests", "Here is the summary you asked for.", the hedge example "should pass", `x-gate-reviewer`, the `.omo/ulw-loop/s1/` paths, the `boulder.json` fixture shape with work `w1`, `.omo/plans/demo.md` and "fix login" were replaced with new values ("Every test passes now.", "I haven't executed the test suite yet", "Below is the table you requested.", "ought to pass", `qa-gate-reviewer`, `.omo/ulw-loop/qa7/`, work `rel-2` / plan `release-prep`, `.omo/plans/sample-work.md`, "speed up startup"). Remaining overlaps are interface names and field paths. |
| No proposed identifier is an OmO-internal name | pass (`scope`, `store`, `gate`, `driver`, `turn_outcome`, `ReceiptCheckExtension`, `SkillPointerExtension`, `legacy_switches`, `plan_continuation`; crate name `maho-ulw-loop` offered by the owner) |
| OmO-original features | present by owner exception only |

Changes made: §2.4/§2.5/§2.6 interface-fact markings and example ids; §3.2 message facts; §3.3
frame interval; §3.2/§4.3 cap, idle and retry numbers; §2.14, §3.6, §4.7 and §5.5 tests and
real-surface checks; §4.1 example; §4.3 continuation and reminder facts and skip tokens; §5.1
examples and mask length; §5.4 nudge and gate facts; §7.1 binding form.
