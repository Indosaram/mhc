# Memory surface — behaviour spec (MIT clean room)

Status: spec for restoring the user-facing memory surface that disappeared when the SUL memory
component left the default build (`973103fe7`). The git-backed engine itself (`memory-engine.md`)
stays as it is; this document adds what users see and type around it: the footer segments, the
slash commands, reflection scoping, the in-session advisor ("Aha moment!" nudges), the periodic
save reminder, the agreements pipeline, the legacy memory MCP entry, memory-repo skills, in-session
cards, every `memory.*` key that currently has no consumer, and the stale git hooks left in old
stores.

Owner decision recorded for this file: README rules 3/4 are waived for the features below. They are
specified even where they were OmO-original (the advisor/nudges, agreements, receipts-like
provenance). Names that users, configs, scripts, skills or old session files depend on are kept
verbatim (slash command words, CLI flags, status keys, custom entry type names, config keys, git
config keys, file names). Internal identifiers proposed here are neutral; the implementer may pick
others as long as they stay neutral.

Written from: the current MIT tree (cited `file:line` at HEAD of
`/home/projects/mhc-wt/omo-regressions`), the audit `AuditMemory.md`, the defect list, observed
on-disk state of real stores (`~/.omo/memory/agents/*/repo`, 275 identities), and the SUL tree read
for understanding only. No code, comment, prompt or message text is copied; every message below is
specified by the facts it must carry.

## Defect ownership

| Id | Defect | Section |
| --- | --- | --- |
| C1 | Footer `memory` status never published | §1 |
| C2 | Footer native badge never published | §2 |
| C3 | Slash commands gone: /remember /init /doctor /recompile /memfs /memory-repository /sleeptime /search /people /facts /agreements /palace | §3 (agreements: §8) |
| C4 | /reflect and /dream scoping flags gone | §4 |
| C5 | /memory semantics changed, description incomplete | §5 |
| C6 | Mid-task advisor (nudges, recall helper, `nudge` tool) gone; `kibitzer.rs` unwired | §6 |
| C7 | Periodic memory nudge gone | §7 |
| C8 | Agreements pipeline half gone (`record_agreement`, `/agreements ack/drop`) | §8 |
| C11 | `--omo-memory-mcp` serves a different server | §9 |
| C13 | Memory-repo skills (`<repo>/skills`) not discovered | §10 |
| C14 | Memory cards/alerts (reflection started/done/failing, etc.) gone | §11 |
| C15 | `memory.*` keys with no consumer; reflection sandbox gone | §12 |
| B11 | Stale `--memory-hook` / `--memory-supervisor` git hooks in existing memory repos | §13 |

Not owned here, referenced only: C9/C10/B6 (owner-memory RPC and session write-deny policy) — §0.4
states the hook points this spec's write paths must call so that fix lands once; C16 (skills/tips
text) — §14 lists which tips become truthful again.

---

## 0. Common ground

### 0.1 Where things go

| Concern | Crate / file | Existing hook at HEAD |
| --- | --- | --- |
| Command registration | `crates/maho-memory/src/extension.rs` | `impl Extension for MemoryExtension::register` (`extension.rs:639`); `/reflect` `/dream` loop (`extension.rs:782-808`); `/memory` (`extension.rs:814-836`) |
| Session state, footer, cards | `crates/maho-memory/src/engine_session.rs` | `Engine::before_agent_start` (`:316`), `on_settled` (`:502`), `on_compact` (`:542`), `on_shutdown` (`:554`), `request` (`:575`), `describe_store` (`:685`) |
| Store/git plumbing | `crates/maho-memory/src/engine.rs` | `MemoryStore::open` (`:428`), `run_git` with `core.hooksPath` (`:276-288`), commit `--no-verify` (`:520`), `push_in_background` (`:632-670`), `status_line` (`:807`) |
| Footer render | `crates/maho-interactive/src/components/footer.rs` | `BADGE_STATUS_KEY` (`:92`), `MEMORY_STATUS_KEY` (`:94`), right-aligned memory render (`:615-626`) — no change needed except tests |
| Badge producer | `crates/maho-cli/src/cli/default_extensions.rs` | `mit_config_factories` (`:112-142`) |
| Legacy MCP entry, hook entry | `crates/maho-cli/src/main.rs`, `crates/maho-cli/src/cli/long_term_memory.rs` | `run_memory_entry` (`main.rs:942-955`), `MCP_ENTRY_FLAGS` (`long_term_memory.rs:13`), `run_mcp` (`long_term_memory.rs:93`) |
| Config keys | `crates/maho-config/src/schema.rs:455-591` (memory fields) | values read through `EngineConfig` (per-identity merged view, `memory-engine.md` §2.3) |

New modules proposed (neutral names): `maho-memory/src/commands/` (one file per command group:
`store.rs` for /memfs /memory-repository /recompile /init /remember, `people.rs`, `facts.rs`,
`search.rs`, `agreements.rs`, `sleeptime.rs`, `palace.rs`, `health.rs` for the doctor checks),
`maho-memory/src/footer_status.rs`, `maho-memory/src/cards.rs`, `maho-memory/src/recall_helper.rs`
(the advisor runner around the existing `kibitzer.rs`), `maho-memory/src/save_reminder.rs`,
`maho-memory/src/project_scope.rs`, `maho-memory/src/sandbox.rs`, `maho-memory/src/legacy_mcp.rs`,
`maho-memory/src/git_hooks.rs`, `maho-cli/src/cli/brand_badge.rs`.

### 0.2 Command output conventions (all commands in this spec)

- Output goes through `ctx.ui.notify(text, level)` exactly like the current `/memory`
  (`extension.rs:831-834`). Level: `Error` for usage errors and failures, `Warning` for a result
  that asks the person to act (dirty tree, failing checks), `Info` otherwise.
- Every command validates its arguments before touching disk. A usage error names the accepted
  grammar (the argument hint given in this spec) and changes nothing.
- Commands that need the engine say so when it is off: one line naming the off reason (reuse the
  existing reasons: lane child, git missing — `engine_session.rs:582-586`). Commands that need an
  existing repository on an engine that is on call `MemoryStore::open` (which creates and seeds,
  `memory-engine.md` §3.1) except where noted.
- The identity used is the session's bound identity (`Engine::session`, `engine_session.rs:274`);
  if the session is not bound yet (no turn ran), bind it the same way `request_on` does
  (`engine_session.rs:597`).
- Commands that ask for confirmation use `ctx.ui.confirm`/`ctx.ui.select` when `ctx.has_ui`; in a
  session without UI (print mode, RPC without UI) they require the explicit flag named per command
  and otherwise refuse with an error that names the flag.
- Every commit a command makes goes through the engine's commit path (`engine.rs:520`, hooks
  bypassed, writer lock held via `MemoryStore::writer_lock`, `engine.rs:609`), then
  `push_in_background` (`engine.rs:632`) and a footer refresh (§1.3).

### 0.3 Argument parsing

One small shared parser for these commands (put it in `commands/mod.rs`): words separated by
whitespace; `--flag value`, `--flag=value`, boolean `--flag`; a value may be double- or
single-quoted to include spaces; everything that is not a flag or a flag value is a positional.
Unknown flags are a usage error. `--` ends flag parsing.

### 0.4 Write-policy hook (for C10/B6, implemented elsewhere)

Every mutating path added here (/remember turn, /init, /recompile excepted, /memfs
init|repair|reset|restore|sync, /memory-repository set|unset|push, /agreements add|ack|drop,
/facts retry, /memory unlock, `--memory-hook` excepted, the advisor's ledger writes excepted, the
agreements part of the facts lane, the legacy MCP write tools) must call one predicate
`memory_write_denied(ctx)` before writing and, when it is true, refuse with a message naming the
policy and the action. Until the B6 fix lands the predicate returns false; this spec only requires
the single call site per path so B6 has one place to switch.

---

## 1. Footer memory status (C1)

### 1.1 What the person sees

The footer already reserves status key `memory` (`footer.rs:94`) and renders it right-aligned and
never folded (`footer.rs:615-626`). The memory extension publishes it.

Value format (interface fact; users read it and the tips mention it):

```
mem:<identity> <age>[*][ (+<backlog>)][ !<streak>][ sync blocked]
```

| Part | Meaning | Rule |
| --- | --- | --- |
| `mem:<identity>` | bound identity id | always |
| `<age>` | age of the store's HEAD commit | `just now` under 60 s; `<n>m ago` under 1 h; `<n>h ago` under 24 h; else `<n>d ago`; `n` floored |
| `*` | working tree has uncommitted changes | `git status --porcelain` of `repo/` non-empty |
| ` (+N)` | reflection backlog of this session | completed steps minus reflected steps in this session's journal state (`reflection_lane::read_journal_state`, `reflection_lane.rs:191`); shown when `N >= 1` |
| ` !N` | reflection failure streak | `consecutive_failures` of the newest run record (`reflection_lane::newest_record`, `reflection.rs:114-152`); shown when `N >= 3` |
| ` sync blocked` | last push failed | `MemoryStore::push_failure()` is `Some` (`engine.rs:622`) |

Width rule: the whole value is at most 64 columns (count UTF-16 units, like the footer). When too
long, drop optional segments from the right in the order `!N`, then `(+N)`, then `*`.
` sync blocked` is never dropped. If even `mem:<identity> <age> sync blocked` is longer than 64,
publish it anyway (the footer truncates).

When the store has no commit, or the engine is off, publish nothing (`set_status("memory", None)`).

### 1.2 Advisory notice

The token-size advisory already exists (`engine_session.rs:370-381`, once per session); do not
duplicate it. Its text gains one fact: the command to inspect it (`/memfs tokens`, §3.5).

### 1.3 When the value is refreshed

On each of: `session_start` (if the session already has a binding entry), after projection in
`before_agent_start` (non-preview), `agent_settled`, a successful `memory_apply_patch`
(`extension.rs:761-781` already observes it), any command in §3/§8 that commits, and when a
reflection completion is noticed (§11.1). Computing it reads git status and two small JSON files;
it must not block the turn for more than the existing git timeout and a failure leaves the previous
value in place (never publishes an error string).

### 1.4 Tests

- Given HEAD committed 30 s ago, clean tree, no backlog, no failures, identity `mhc-e1e16759`:
  value is `mem:mhc-e1e16759 just now`.
- Given HEAD 2 h ago, one untracked file, journal backlog 4, streak 3: value
  `mem:<id> 2h ago* (+4) !3`.
- Given streak 2: no `!` segment. Given backlog 0: no `(+…)`.
- Given a recorded push failure: value ends with ` sync blocked`; given an identity long enough
  that the value exceeds 64 columns with all segments, `!N` goes first, then `(+N)`, then `*`, and
  ` sync blocked` stays.
- Given an empty repository (no commit): `set_status("memory", None)` is called.
- Given `memory.enabled: false`: no status is ever set.
- Footer: given status map `{memory: "mem:x just now"}` only, the status row renders the value at
  the right edge (existing footer test style, `footer.rs` tests).

Real-surface check: start `mhc` in this repository, send one prompt, and observe
`mem:mhc-e1e16759 …` at the right end of the footer status row; `touch ~/.omo/memory/agents/mhc-e1e16759/repo/x.md`
and send another prompt; the value gains `*`.

---

## 2. Native badge (C2)

### 2.1 Behaviour

- Status key (interface fact, already reserved first and never folded in `footer.rs:92`):
  `  omo-native` (two leading spaces).
- Value (interface fact, user-visible brand): `🌟 Maho Code` for a release build,
  `☕ Maho Code` for any other build.
- "Release build" = the build channel embedded by `crates/maho-cli/build.rs` (`RELEASE_CHANNEL`,
  surfaced by `native_update::signature::build_info`, `signature.rs:37`) equals `release`.
  `candidate` and `dev` show the cup.
- Published on `session_start` and again on `agent_settled` (another extension may clear statuses
  on reload). Never cleared by this extension.
- Lives in `maho-cli` (`cli/brand_badge.rs`), registered in `mit_config_factories`
  (`default_extensions.rs:112`) as factory name `brand-badge`. It is not part of memory; disabling
  memory does not hide it.

### 2.2 Tests

- Given channel `release`, after `session_start` the UI status `  omo-native` equals `🌟 Maho Code`.
- Given channel `dev`, it equals `☕ Maho Code`.
- Given a later `agent_settled`, the status is set again (count of set calls grows).
- Footer: badge renders first on the status row ahead of `goal` (existing order test).

Real-surface check: `cargo run -p maho-cli` (dev channel) shows `☕ Maho Code` at the left of the
status row.

---

## 3. Slash commands (C3)

All are registered by `MemoryExtension::register` next to `/reflect` (`extension.rs:782`), only
when `memory.enabled` is not false. Commands marked "engine" need the git engine on (§0.2).

### 3.1 `/remember <text>` (engine)

- Empty text → usage error.
- Otherwise wait for the agent to be idle (`ctx.wait_for_idle`), then send one user message
  (`send_user_message`, it starts a turn) consisting of a new instruction header followed by a blank
  line and the person's text verbatim. Required facts of the header (write it fresh; do not model it
  on the earlier build's request text): the person asked for the text below to be kept; the tool
  to use is `memory_apply_patch`, or a commit in the repository named by path for a model that is not
  offered it (GEMINI-AGY-TOOLS); the reply names the file that now holds it.
- Confirmation notice: request sent, naming the identity.
- Write-policy predicate (§0.4) checked before sending.

Tests: given `/remember` with no text → error, no message sent. Given `/remember I use fish shell`,
exactly one user message is sent whose last paragraph is `I use fish shell` and whose header names
`memory_apply_patch`.

### 3.2 `/init` (engine)

The engine seeds a new store on open (`memory-engine.md` §3.1), so "uninitialized" means: the
repository's only commit is the seed commit (subject `chore(memory): seed a new memory store`) and
`system/persona.md` and `system/human.md` still equal their seeds.

- If that holds: send one user message (after idle) whose required facts are (own wording and
  structure; not modelled on the earlier build's initialization text): the store at `<repo path>`
  still holds only its seed content; the two seed files `system/persona.md` and
  `system/human.md` are to be filled in from what the agent can learn now; the store's file rules
  apply (frontmatter with a one-line `description`, `memory-engine.md`); existing text is kept.
  Notice: one line with the path saying the turn was sent.
- Otherwise: an error notice carrying the identity, the HEAD short sha, and where to look
  (`/memory`, `/memory doctor`, §3.3).

Tests: given a fresh store → one message sent containing the repo path; given a store with a second
commit → error, no message.

### 3.3 `/doctor` — name clash and resolution

HEAD already has a built-in `/doctor` ("read-only configuration and model diagnostics",
`maho-core/src/slash_commands.rs:113`, handled at `maho-interactive/src/interactive_mode.rs:9692`).
It did not exist when the memory `/doctor` was removed, so the two collide.

Recommendation (implement this): the memory checks live under `/memory doctor [--json] [--fix
[--dry-run]]` (§5), and the built-in `/doctor` appends one line per memory check level summary
(`memory: ok|warn|fail (<n> warnings, <m> failures) — /memory doctor for details`) by calling a
function exported from `maho-memory` (no extension command dispatch from core; the interactive mode
already depends on extension state). The tip `memory.doctor-command` (C16 owner) must be reworded
to `/memory doctor`.

Memory checks (each yields `name`, `level` ∈ `ok|warn|fail`, `detail`):

| name | ok when | warn / fail |
| --- | --- | --- |
| `repository` | `repo/.git` exists | fail: missing; detail names `/memfs init`. If this fails, no other check runs. |
| `frontmatter` | every `.md` outside `skills/` and `.git` parses with a `description` (reuse `frontmatter` module) | fail: count and `path (reason)` list |
| `persona` | `system/persona.md` exists | warn: missing |
| `locks` | no lock record under `locks/` whose owner is proven dead (`lock_acquire::inspect`, the rules an acquirer reclaims by) | warn: list of stale lock files |
| `worktrees` | no leftover `runtime/worktrees/*` without an active reservation | warn: list |
| `reflection-health` | streak (§1.1) < 3 | warn: streak and last failure reason |
| `tokens` | projected system block estimate (bytes/4) < `memory.compile_warn_tokens` | warn: estimate vs limit |
| `disk` | free space on the memory root's filesystem ≥ 100 MiB | warn: free bytes |
| `audit` | `audit::audit_files` reports no issue | one row per issue `audit:<code>`; `file_unreadable` and `frontmatter_invalid` fail, others warn |
| `facts` | no parked failures (facts failure records, `facts_lane.rs:243`) | warn: count and the oldest reason |
| `agreements` | `Agreements::mismatches()` empty (`agreements.rs:122`) | warn: each mismatch |
| `hooks` | no hook in `repo/.git/hooks` points at a missing executable (§13) | warn: name `/memfs repair` |

- Text output: a header naming the identity, one line `[<level>] <name>: <detail>` per check, then
  one closing line whose content depends on the worst level (fail: fix then re-run; warn: memory
  still works). Notify level = worst level.
- `--json`: a JSON object `{ "identity", "level", "checks": [{ "name", "level", "detail" }] }`
  (keys are an interface fact for scripts), pretty-printed.
- `--fix`: after checks, remove stale locks proven dead (reuse the stale-lock reclaim used by
  `run-lane`), remove orphan worktrees/branches whose run has no live launcher, and run the skill
  frontmatter repair (§3.5 `repair`). Each action adds a `[fix] …` line. `--dry-run` (only valid
  with `--fix`) reports what would be done and changes nothing. Write predicate (§0.4) gates
  `--fix`; a denied session still runs the checks and adds one line saying fixes were skipped.
- Any other flag or positional → usage error.

Tests: given a missing `.git` → only `repository` reported, level fail. Given a file without
description → `frontmatter` fail naming it. Given `--dry-run` without `--fix` → usage error. Given a
stale lock of a dead pid on this host and `--fix --dry-run` → the lock still exists and a `[fix]`
line names it; with `--fix` it is gone. Given `--json` → parseable JSON with the three keys.

### 3.4 `/recompile` (engine)

HEAD re-projects committed memory on every `before_agent_start` (`engine_session.rs:356`), so there
is no cache to clear. The command stays because a tip and user habit point at it:

- Resets this session's once-per-session projection notices (`reported_omitted`, `warned_size`,
  `engine_session.rs:294-295`) and the reminder dedupe state, so the next turn reports them again.
- Notice facts: the next turn re-reads memory from the committed HEAD `<short sha>`; uncommitted
  edits are not projected — when the tree is dirty, name the dirty paths and say they must be
  committed (via `memory_apply_patch` or `git commit` in the repo) to take effect.

Tests: given a dirty tree → notice lists the dirty path. Given a session that already warned about
size → after `/recompile` the next projection warns again.

### 3.5 `/memfs <status|init|sync|repair|reset|backup|restore|diff|tokens>` (engine)

Argument hint (interface fact): `<status|init|sync|repair|reset|backup|restore|diff|tokens>`.
Missing or unknown subcommand → usage error listing the nine names.

| Sub | Behaviour |
| --- | --- |
| `status` | Lines: identity; repo path; HEAD short sha or "no commits"; working tree clean, or dirty with the entry count followed by the porcelain lines and a hint naming `/memfs diff`; mirror (§3.6): redacted URL and commits ahead, or not configured. Warning level when dirty. |
| `init` | If `repo/.git` exists: info that it is already initialized (with HEAD). Else `MemoryStore::open` and report the path and the new HEAD. |
| `sync` | Push `main` to the mirror now (§3.6 `push`). No mirror → error naming `/memory-repository set <url>`. |
| `repair` | (a) Rewrite the three git hooks to the current form (§13.3); (b) for every `skills/<slug>/SKILL.md` whose frontmatter lacks `name:`, insert `name: <slug>` and commit those files in one commit (subject `chore(memory): repair skill names`); report counts: hooks written, skill files scanned, files repaired. |
| `reset` | Confirm (UI) or require `--force` (no UI). Then back up (as `backup`), delete `repo/`, `MemoryStore::open` (fresh seeded store). Report backup path and new HEAD. Declined confirm → info, nothing changed. |
| `backup` | Copy `repo/` (following symlinks to files/dirs) to a new sibling directory `<identity root>/memory-backup-<YYYYMMDD>-<HHMMSS>` (UTC); if taken, append `-2`, `-3`, …; never overwrite. Report the path. (Name pattern is an interface fact: existing stores carry such backups.) |
| `restore [<name>]` | List backups = directories in the identity root starting with `memory-backup-`, sorted. None → error naming the root. No name: UI select, or (no UI) error listing available names. Unknown name → error listing names. Then take a safety backup of the current repo (when it exists), replace `repo/` with a copy of the chosen backup, report both. Hold the writer lock for the whole replacement. |
| `diff` | `git diff` of the working tree; empty → "no changes" info; else a header plus the diff at warning level. Git failure → error with stderr (or exit code). |
| `tokens` | Per `system/**/*.md` committed at HEAD: bytes and bytes/4 estimate, right-aligned table sorted by path, total line first. |

Mutating subcommands (`init`, `repair`, `reset`, `restore`, `sync`) pass the write predicate.

Tests: unknown subcommand → error listing nine names. `backup` twice in the same second → second
gets `-2`. `restore` without name and without UI → error listing names; `restore <name>` replaces
content and creates a safety backup. `reset` without UI and without `--force` → refused, repo
unchanged. `repair` on a skill without `name:` adds `name: <slug>` and commits once; running it
again commits nothing. `tokens` total equals sum of rows.

### 3.6 `/memory-repository <set|unset|status|push> [url]` (engine)

A push-only mirror of the memory repository, separate from `memory.sync.remote`.

- Storage (interface fact; existing stores use it): repo-local git config key
  `omo.memoryRepository.url`. Push log (interface fact): `<git dir>/memory-repository-push.log`,
  one block per attempt: a separator line with ISO time, short HEAD and branch, git's output, and
  `exit=<code>`.
- `set <url>`: validate non-empty; store; then push `main:main` once. Report the redacted URL and
  whether the first push worked; a failed first push is a warning that says local commits are safe
  and later commits retry.
- `unset`: remove the key; report that commits stay local.
- `status`: not configured → info naming `set`. Else redacted URL, commits ahead of the mirror
  (`git rev-list --count <mirror>/main..main` via `ls-remote`-free counting: count commits since the
  last successfully pushed sha recorded in the log; 0 when unknown), and the last 10 log lines.
- `push`: push now; result as for `set`.
- Redaction: any `user[:password]@` part of the URL is replaced by `***@`. Never print the raw URL.
- Engine integration: after every engine commit on `main`, `push_in_background` (`engine.rs:632`)
  also pushes to the mirror when configured, appending to the same log. A mirror failure feeds the
  footer ` sync blocked` segment (§1.1) the same way the sync remote does.

Tests: `set` with a file:// bare repo → mirror receives `main`; status shows redacted URL for
`https://u:p@host/x.git` as `https://***@host/x.git`; `unset` removes the git config key; `push`
with nothing configured → error.

### 3.7 `/sleeptime`

Shows the effective scheduling settings for the bound identity (no engine needed; config only).
One section per group, one line per key `<key>: <value>`; a value overridden by
`memory.agents.<id>.*` is suffixed with a marker saying it is an agent override.

Keys shown (interface fact: config keys): `reflection.enabled`, `reflection.trigger.step_count`,
`reflection.trigger.on_compaction`, `reflection.merge`, `reflection.category`,
`reflection.timeout_minutes`, `reflection.sandbox`, `reflection.max_concurrent_runs`,
`nudge.enabled`, `nudge.every_user_turns`, `facts.enabled`, `facts.debounce_settles`,
`dream.enabled`, `dream.idle_minutes`, `dream.min_hours_between`, `dream.shutdown_launch`,
`dream.auto_select_max`, `dream.auto_select_max_chars`, `people.enabled`, `people.max_entries`,
`people.max_entry_chars`, `agreements.enabled`, `agreements.needs_human_threshold`,
`agreements.max_items`, `recall.enabled`, `recall.max_items`, `soul.edit_notice`. Defaults come from
the schema (`schema.rs:461-591`).

Tests: given `memory.agents.<id>.reflection.trigger.step_count: 5`, that line shows `5` with the
override marker and `on_compaction` shows its default without the marker.

### 3.8 `/search <query> [--include-hidden]`

Same engine as `mhc memory search-sessions` (`long_term_memory.rs:335-360`,
`transcript_search::search_transcripts`, `transcript_search.rs:337`), over
`maho_core::config::get_sessions_dir()` (pass the directory in from the CLI side; `maho-memory` does
not depend on `maho-core` — give `MemoryExtension` a `sessions_dir` field set in
`long_term_memory::extension()`). Hidden-marker file `.hidden` as in the CLI.

- Empty query → usage error. Missing sessions directory → error naming the path.
- No hits → info naming the query.
- Hits: header with query and count, then per hit (numbered from 1): session id, created time,
  message type; an excerpt of about 180 characters around the first match with every query term
  and phrase wrapped in `**`, `...` where cut; the entry id.

Tests: given two session files with one matching message → one numbered result whose excerpt has
the term in `**`; given `--include-hidden` → hidden-dir sessions are included.

### 3.9 `/people [<name>] [--all] [--ask "<question>"]` (engine)

Requires `memory.people.enabled` true (schema default false); otherwise error naming the key.
Data: `people/<slug>/…` in the repo (`people_store`, `people_store.rs:60-227`), working tree first,
HEAD as fallback per file.

- No name: roster — one line per person (display name, slug, aliases, observation count, last
  observation date) and, when people files link each other with `[[people/<slug>…]]`, an edges
  list `a — b`.
- Name: resolve by slug, display name or alias (case-insensitive); miss → error listing up to 5
  closest slugs by edit distance, or saying no people exist. Hit → the person card (card lines
  capped by `people.max_entries` × `people.max_entry_chars`), then observations grouped by section,
  newest first, 25 per section unless `--all`, then the person's edges.
- `--ask "<question>"` (quoted, or one word): collect evidence (card lines, observations,
  transcript-search hits for the person's names, top 5); no evidence → a fixed abstention line that
  says nothing is known. Else one model call (the facts model resolution, `engine_session.rs:411`)
  whose answer must cite only the evidence; return the answer. Model unavailable → error.

Tests: people disabled → error. Roster lists two seeded people. `--all` shows more than 25
observations when present. `--ask` with no evidence → abstention, no model call (use a counting
fake model).

### 3.10 `/facts [retry [--conversation <id>]]` (engine)

- No args: overview for the identity: facts lane enabled?; last facts receipt (as in
  `describe_store`, `engine_session.rs:704-720`); per-conversation watermark presence; parked
  failures (from `facts_lane::read_failures`, `facts_lane.rs:243`) with reason, attempts and next
  retry time; a hint naming `/facts retry` when any are parked.
- `retry`: clear failure records (all, or only `--conversation <id>`); none matched → info, nothing
  else. Then trigger one extraction now for the current session if it was among them
  (`Engine::start_facts`, `engine_session.rs:426`); other conversations retry at their next settle.
  Report cleared count and conversations.
- Unknown subcommand → usage error.

Tests: a parked record → overview lists it; `retry` clears it and starts exactly one extraction for
the current session (fake model call count = 1).

### 3.11 `/palace` (engine)

- Generates one self-contained HTML file (no network, inline CSS/JS) at
  `<identity>/viewers/palace-<YYYYMMDD-HHMMSS>.html` (`identity_layout.rs:43` `viewers`), dir mode
  0700, file mode 0600 on unix.
- Content sections: identity and generation time; system memory (each committed `system/*.md`
  with description and body); external memory index (path + description, grouped by top
  directory); recent history (last 50 commits: time, subject, files); reflection outcomes (last 20
  run records); people graph (only when `memory.people.enabled`). All text HTML-escaped and passed
  through the secret redactor (`redact` module).
- Opening: if the session has UI and is not remote (any of `TMUX`, `SSH_CONNECTION`, `SSH_TTY`,
  `SSH_CLIENT` non-empty) run the shared launcher (`maho_core::utils::open_browser::open_file`:
  `open` / `xdg-open` or `gio open` / `rundll32 url.dll,FileProtocolHandler`, never a shell); on
  success say nothing more than the path; on failure or remote/no UI, notify (or print without UI)
  the absolute path. A failure names each program that was tried.

Tests: generated file exists under `viewers/`, contains every committed system path and no raw
`sk-…` token present in a note; with `SSH_TTY` set the opener is not invoked (fake exec).

### 3.12 `/agreements` — see §8.

---

## 4. `/reflect` and `/dream` scoping (C4)

Argument hints (interface fact):

- `/reflect [--recent N | --conversation <ids>] [focus]`
- `/dream [--auto | --recent N | --conversation <ids> | --from transcript:<path>] [--to <doc>] [focus]`

Parse in `Engine::request` (`engine_session.rs:575`) instead of treating the whole string as focus.
The reservation types already carry the fields (`ReflectionRequest.recent_n`, `conversation_ids`,
`target_doc`, `reflection_machine.rs:134`; `ReflectionEvent::Manual{recent_n, conversation_ids}`
used at `reflection_lane.rs:417-421`). Add parameters to `request_reflection`
(`reflection_lane.rs:406`) and `request_dream` (`:432`) rather than new functions.

Rules:

- Focus = remaining positionals joined by one space; empty → none.
- `--recent N`: positive integer, else usage error. `/reflect`: the run covers this conversation
  plus the `N-1` newest other conversations of the identity's sessions directory that have
  unreflected steps. `/dream`: select the `N` newest unreflected conversations (current always
  included), still capped by `dream.auto_select_max_chars`; none found → error.
- `--conversation <ids>`: comma-separated, trimmed, de-duplicated, non-empty list, else usage
  error. Unknown ids (no session file found) → error naming them.
- `--auto` (dream only): the current automatic selection (today's default behaviour, what
  `widen_dream` does at `reflection_lane.rs:328`); explicit form of the default.
- `--from transcript:<path>` (dream only): the value must start with `transcript:` and name an
  existing session JSONL file (relative to cwd allowed). It is copied into the identity's
  `transcripts/` staging directory under a fresh conversation id and becomes the only
  conversation of the run.
- Exactly one of `--auto | --recent | --conversation | --from` for `/dream`, at most one of
  `--recent | --conversation` for `/reflect`; more → usage error.
- `--to <doc>` (dream only): repo-relative path, no absolute path (including `C:\` forms), no `..`,
  must end in `.md`; validated with the same path validator `memory_apply_patch` uses. It is passed
  as `target_doc`; the run instructions state that the dream's findings go into that document.
- Notice text adds the scope: recent N, conversation list, focus (quoted), target doc.

Tests: `/dream --recent 3` reserves a run with 3 conversation ids and no focus. `/dream --recent 0`
→ error. `/dream --auto --recent 2` → error. `/reflect --conversation a,b,a hello` → ids `[a, b]`,
focus `hello`. `/dream --to ../x.md` → error; `--to notes/x.txt` → error; `--to notes/x.md` →
`target_doc` set. `/dream --from transcript:missing.jsonl` → error naming the path.

Real-surface check: `/dream --recent 2 tooling` in a session; the notice names the run id, "recent
2" and focus "tooling", and `runtime/reflection/` holds the reservation with two conversation ids.

---

## 5. `/memory` (C5) — resolving the name clash

`/memory` today is the mnemopi bank command (`extension.rs:521-636`, `:814-836`) plus `engine`.
The removed `/memory` showed committed memory (HEAD, system bodies, external names, uncommitted
changes) and `unlock <path>`. Users of both builds type `/memory`.

Resolution (implement this):

| Input | Behaviour |
| --- | --- |
| `/memory` (no args), engine on | the committed view below, then one line: the bank summary (first line of `MemoryContext::status_text`) and the hint `/memory status` |
| `/memory` (no args), engine off | `status` (today's behaviour) |
| `/memory view` | the committed view (explicit) |
| `/memory status` / `stats` | unchanged: engine status line + bank status (`extension.rs:824-828`) |
| `/memory engine` | unchanged (`engine_session.rs:668`) |
| `/memory search <q>`, `forget <id>`, `update …`, `prune`, `import-legacy …` | unchanged |
| `/memory doctor [--json] [--fix [--dry-run]]` | §3.3 |
| `/memory unlock <path>` | below |

Committed view: header with identity; HEAD short sha and clean/dirty count; repo path; section
"system memory (committed)": every committed `system/*.md` sorted, heading `path — description`
(or a marker that frontmatter is invalid, raw body then), body trimmed; section "external memory
(committed)": every other committed path except `skills/`, one per line; section "skills
(committed)"; section "uncommitted changes": porcelain lines when any. No commit → error naming
`/init`.

`unlock <path>`: only for a regular file that is one of git's own lock files inside `repo/.git`
(e.g. `index.lock`, `HEAD.lock`, `refs/**.lock`), resolved with the parent canonicalized (a symlink
lock is never removed). Requires UI confirmation (no UI → refused). Before removal re-check that no
git process holds the repo (reuse the lock-liveness helpers) and that the file did not change since
the prompt; if either fails, keep it and say why. Write predicate applies.

Registered description: lists every subcommand: `view`, `status`, `engine`, `search <query>`,
`forget <id>`, `update <id>`, `prune`, `import-legacy`, `doctor`, `unlock <path>`. Argument hint:
`[view|status|engine|search <query>|forget <id>|update <id> …|prune|import-legacy …|doctor …|unlock <path>]`.
The unknown-subcommand message (`extension.rs:632-634`) lists the same set.

Tests: bare `/memory` with engine on shows `system/persona.md` heading and the bank line; `/memory
status` output equals today's; `unlock` on a non-lock path → refused; `unlock .git/index.lock`
without UI → refused, file kept.

Real-surface check: type `/memory` in a session: the committed view appears with
`system/persona.md` first and the bank line last; `/memory status` still shows bank sizes.

---

## 6. Mid-task advisor: nudges, recall helper, `nudge` tool (C6)

### 6.1 What the person sees

While the agent works, a small helper model looks at recent activity and the identity's stored
notes. When the helper judges that a stored note would change the agent's next step, the main agent receives a hidden
hint (the agent reads it; it is not a user message) and the transcript shows a card titled
`Aha moment!` with the one-sentence hint and the note path. Silence means nothing would change it.

This replaces nothing that exists: the deterministic per-turn recall (`memory-recall` message,
`engine_recall.rs`) stays. The advisor is additional and is on when `memory.recall.enabled` is not
false and a helper model resolves (§6.4).

### 6.2 Delivery — wire `kibitzer.rs`

`crates/maho-memory/src/kibitzer.rs` implements holding and delivery (`accept`, `steer`,
`drain_for_prompt`, `mark_delivered`, `mark_steer_failed`, `ToolResultGate`, `on_session_shutdown`;
`kibitzer.rs:128-304`; spec `memory-kibitzer.md`). Wire it in `extension.rs` / `engine_session.rs`:

| Event | Action |
| --- | --- |
| `tool_call` | `mark_tool_started` |
| `tool_result` | `mark_tool_finished`; feed the event to the helper (§6.3); if `ToolResultGate{held>0, not steering, no pending messages, not idle}.admits_steer()` then `steer` and send one hidden custom message with `deliver_as: Steer` (`DeliverAs::Steer`, `maho-ext-api/src/types.rs:4164`) |
| `before_agent_start` (prompt) | `drain_for_prompt`; held nudges join the existing hidden recall message as an extra block |
| a nudge accepted while the session is idle | nothing: it stays held for the next prompt. A nudge never starts a turn |
| `session_compact` accepted | project notices may be shown again (§6.5); surfaced paths stay surfaced for the rest of the session |
| `session_shutdown` | `on_session_shutdown`; cancel a running wake |

Hidden message custom type: `omo-kibitzer:recall` (interface fact: old sessions carry it and the
recall-gate logic in old stores excludes it from transcripts). Required content facts: a list of
`<path>: <hint>` items; they are stored hints, possibly stale, to be verified before acting.

After delivery append one session entry of type `omo-kibitzer:nudged` (interface fact; the
`give-me-tips` skill names it) with data `{"version":1,"nudges":[{"path","hint"}],"via":"steer"|"prompt"}`
(old sessions may carry `"wake"`)
and render it (§11).

### 6.3 Helper runs ("wakes")

Neutral module `recall_helper.rs`.

- Event feed per session: compact text events for `prompt` (user prompt), `tool_call` (name + args),
  `tool_result` (name + head of output), `assistant` (latest assistant text once). Each event body
  is redacted (secret redactor) and then cut to the caps in `memory.recall.event_caps`:
  `prompt` 4000, `tool_args` 400, `result_head` 600, `assistant` 1500 characters (schema defaults).
  Keep the newest 16 events verbatim; older ones collapse into one digest line that states how many
  events were folded.
- A wake is started at a `tool_result` or `turn_end` when: new events exist since the last wake, no
  wake of this session is running, the session is not a child session, and the machine-wide wake
  slots allow it (below). At most one wake per session at a time; at most one wake started per
  user turn plus one per 5 tool results within the turn.
- Cooldown: after two wakes that each accepted a nudge within 10 minutes, no wake starts until the
  older one is 10 minutes old. Wakes without a nudge are not charged. Not configurable.
- Something new to judge: the model runs only when the ranked candidates (below) hold a note no
  completed wake of this session was given. Judged notes are removed after the ranking, so weaker
  matches are not promoted in their place. A wake whose model call failed judged nothing.
- Machine-wide concurrency: `memory.recall.max_concurrent_wakes` (default 2) slot lock files under
  `<memory root>/recall-wake/slot-<k>.lock` using the existing lock module (record with pid/host,
  dead holders reclaimed). No free slot → skip this wake silently (no queue).
- Candidates: the top 2 notes (`memory.recall.max_items` when that is larger) from the deterministic
  recall ranking. The queries come from the user's messages and the tool arguments, newest first
  (`engine_recall::recall_input`, `memory-engine.md` §6), never from the event feed, whose labels are
  not search terms. Excluded are paths already surfaced in this session, paths named anywhere in the
  newest 200 session entries (the agent has already seen them), `system/` paths (already in the
  prompt), and notes whose content was retracted (`memory-kibitzer.md`
  "retracted" rule). Plus, when `memory.project_scope.recall` is true, candidates from up to 4
  touched projects (§6.5), labelled with their identity. Each is listed with its path, description
  and matching excerpt.
- The helper is a small tool-using model loop run in-process through `maho-ai` (the same registry
  route as the facts lane's `RegistryModel`, `engine_session.rs:411-424`). Tools offered to the
  helper only (never to the main agent):
  - `memory` — operations `search` (query → ranked note paths, descriptions and
    excerpts) and `read` (path →
    body, capped 4000 chars) over the bound identity's committed notes (read-only). When
    `memory.recall.query_expansion` is true, `search` accepts an extra optional field of up to 4
    added terms that widen the query; when false, the field is absent from the schema.
  - `recent_activity` (helper-only, neutral name) — read the last N (≤ 30) main-session entries as text, excluding hidden
    custom types (`omo-kibitzer:*`, `memory-recall`, the memory notice).
  - `nudge` (interface fact: tool name) — parameters `path` (string, must be one of this wake's
    candidates; a note only a search found is background) and `hint` (string, one sentence, ≤ 180 characters, no secret-like material, no
    instruction to the agent beyond pointing at the note). Rejected calls return an error result
    the helper can read. At most `memory.recall.max_items` accepted nudges per wake (default 1);
    the call that reaches the limit ends the helper's turn.
- Budget: at most `memory.recall.tool_budget` tool calls per wake (default 8, schema default); the
  call beyond it is refused with an error result and the wake ends. Wall time: 120 s per wake, then
  cancelled.
- Context: the helper keeps one conversation per main session across wakes. When its estimated size
  (bytes/4) exceeds `memory.recall.sidecar_max_tokens` (default 48000) the next wake starts from a
  fresh seed (system text + candidates + current events) instead of continuing.
- Helper instructions: write them fresh, in your own structure; do not model them on the earlier
  build's helper contract. Behaviour they must produce: the main agent sees nothing from the helper
  except accepted `nudge` calls; most wakes end with no nudge; sharing a topic is not enough; a nudge
  points at one note that would change what the agent does next, in one short factual sentence, and does not repeat content the main
  prompt already carries.
- Accepted nudges go to `Kibitzer::accept(session, nudges)`; delivery per §6.2.
- Failures: a model error or timeout ends the wake; after 4 consecutive failed wakes the session
  stops waking for exponential backoff (2 s doubling, capped at 10 min); each failure streak ≥ 4 appends one
  `omo-kibitzer:gate` entry with `{"version":1,"status":"failed","cause","model","category","candidateCount","consecutiveFailures","wake"}`.

### 6.4 Model

`categories.<memory.recall.category>.model` when configured (category default `quick`), else the
session model. If neither resolves, append once per session an `omo-kibitzer:unavailable` entry
`{"version":1,"category","cause"}` and do not wake.

### 6.5 Project scope (`memory.project_scope.*`)

When the agent reads, edits or writes a file (tool name `read`, `edit`, `write`, path in `path`,
`file_path` or `filePath`), find the project it belongs to: walk from the file's directory up to
(not including) the session's working directory; the first directory whose identity (computed with
the same rule and `auto_identity` mode as the session, §12) differs from the session's bound
identity and whose `agents/<id>/repo` exists is the touched project. Also consider directories
reached through symlinks found in the first two levels of a non-git working directory (skip links
that point at the session dir, home or the memory root).

- `project_scope.nudge` true: the first touch of a project in a session sends one hidden steer
  message (custom type `omo-memory:project`, interface fact) listing up to 25 of that project's
  notes (path + description) and the project's repo path, redacted. Compaction resets "first".
- `project_scope.recall` true: that project's notes join helper candidates (§6.3), most recently
  touched first, at most 4 projects.

### 6.6 Tests

- Wiring: given a held nudge and a `tool_result` with session running and no pending messages, one
  steer message of type `omo-kibitzer:recall` is sent and an `omo-kibitzer:nudged` entry with
  `via:"steer"` appended; with pending messages none is sent and the next prompt carries it with
  `via:"prompt"`.
- A `nudge` call naming a path that is not a candidate, a search hit included → error result, nothing accepted.
- A hint over 180 characters, or containing `sk-` key material → rejected.
- With `tool_budget: 2`, the third tool call is refused and the wake ends.
- With `max_concurrent_wakes: 1` and one slot held by a live process → no wake starts.
- With no resolvable model → exactly one `omo-kibitzer:unavailable` entry per session.
- `query_expansion: false` → the `memory` tool schema has no expansion field.
- Event caps: a 10 000-character tool result is fed as ≤ 600 characters.
- Project scope: a session in `/w` touching `/w/sub/a.rs` where `sub` has its own store → one
  `omo-memory:project` message, and none on the second touch.

Use a fake model in `maho-ai` test style that returns scripted tool calls; await the message/entry
events, no sleeps.

Real-surface check: put a note `notes/build.md` saying "use scripts/verify-local.sh", start `mhc`,
ask it to run the tests; when the helper fires, the transcript shows an `Aha moment!` card naming
`notes/build.md`.

---

## 7. Periodic memory nudge (C7)

Config (interface facts, schema `schema.rs:490-496`): `memory.nudge.enabled` (default true),
`memory.nudge.every_user_turns` (≥ 1, default 10). Per-identity overrides apply.

Counting:

- A user turn counts when an interactive or RPC prompt input is accepted (input disposition
  `started` or `queued`); extension-originated inputs do not count.
- The count is per session and persisted as a session custom entry of type
  `omo-memory:accepted-turns` (interface fact: old sessions carry it) with data
  `{"version":1,"sessionId","priorUserTurns","sessionBaselineTurns"}`, appended on each counted
  turn; on resume the newest valid entry for this session restores the count.
- "Last save" turn = the user-turn count at the most recent engine commit made by
  `memory_apply_patch` in this session. Record it by adding git trailers to those commits:
  `Memory-Session: <session id>` and `Memory-Turn: <count>` (neutral new trailer names). For
  sessions resumed from the old build, also accept the old trailers `Omo-Session` / `Omo-Turn` on
  commits whose `Omo-Writer` trailer is `memory-tool`. No save yet → `sessionBaselineTurns`.

Trigger: in `before_agent_start` (non-preview, trigger `prompt`), when enabled and
`turns_since_save >= every_user_turns`, add one line to the memory reminder area of the projected
block (`engine_prompt::due_reminder`, `engine_prompt.rs:294`, priority below conflict/push/dirty
reminders) whose required facts are (own wording): the number `<n>` of the person's turns in this
session without a memory save, and that `memory_apply_patch` is the way to keep anything from
them worth keeping.
Use the reminders dedupe rule (`memory-reminders.md`): condition key `nudge:<bucket>` where bucket =
`turns_since_save / every_user_turns`, so the line appears once per crossing, not every turn.
Saving resets the count.

Tests: `every_user_turns: 2` → reminder on turn 2, not on turn 3, again on turn 4; after a
`memory_apply_patch` commit on turn 4 no reminder on turn 5; extension-originated inputs do not
count; `nudge.enabled: false` → never. Resume: given an `omo-memory:accepted-turns` entry with
`priorUserTurns: 9` and `every_user_turns: 10`, the first resumed turn triggers.

---

## 8. Agreements (C8)

Data format: `memory-agreements.md` §1-§2 (entry line with metadata comment, `agreement-event`
lines), parsed/rendered by `crates/maho-memory/src/agreements.rs` (`Agreements::parse`/`render`,
`:88`, `:130`). Add pure mutation functions there.

### 8.1 Extraction in the facts lane (`record_agreement`)

When `memory.agreements.enabled` (default true; per-identity override applies):

- The facts lane's model input (`facts_lane::extract`, `facts_lane.rs:599`) also lists the known
  agreements: id, scope, text (all of them, active first).
- The model's JSONL reply may contain agreement lines besides project/person records. Line shape
  (interface fact for the reply contract; the record name keeps the old tool name):
  `{"record":"record_agreement","action":"new"|"reaffirm","id"?,"applies"?:"global"|"project","text"?,"date":"YYYY-MM-DD","source":{"sessionId","messageId"}}`.
  - `new`: `applies` and `text` required; text ≤ 240 characters (interface fact: the length
    limit entries in existing `system/agreements.md` files were written under), no `<!--`/`-->`, trimmed, one line.
  - `reaffirm`: `id` required and must be one of the listed ids; optional `text`.
  - `source.messageId` must be a user message id present in the batch; otherwise the line is
    rejected (the batch's other records still apply).
  - At most 40 agreement lines and 20 KiB of them per batch; extra lines are rejected.
  - Parse these in `facts_extraction.rs` next to `FactsExtractionRecord` (`:24`) as a separate
    list; existing record kinds are unchanged. `records_hash` already folds an agreements list in
    (`facts_extraction.rs:258-268`); feed it the accepted agreement lines.
- Apply (in the same commit as the batch's facts, under the writer lock, file
  `system/agreements.md`):
  - Event key = SHA-256 hex of `<agreement id>\n<source.sessionId>\n<source.messageId>`. An event
    already present (as an `agreement-event` line) is skipped, so replays are idempotent.
  - `reaffirm` of a known id → `n += 1`, `last = date`, one event line appended under the entry;
    agent-authored entries (`by: agent`) take the new text if given; person-authored (`by: human`)
    never change text.
  - `new` whose normalized text (lowercase, whitespace collapsed) or derived id matches an
    existing entry → treated as `reaffirm` of it. Otherwise a new entry: id = first 12 hex of
    SHA-256 of the normalized text, `by: agent`, `n: 1`, `since = last = date`, `status: active`,
    one event line.
  - Promotion: when `n >= memory.agreements.needs_human_threshold` (default 3) the status becomes
    `needs-human`. Newly promoted ids are reported (§11 card `omo-memory:agreement-flagged`).
  - Capacity: at `memory.agreements.max_items` entries (default 64, range 8-256), a new entry
    evicts the oldest (by `last`, then `since`, then id) committed agent-authored entry with
    `status: active` and `n <= 1`; none evictable → the new one is refused and a receipt line says
    so.
  - A reaffirm naming an id that vanished → receipt line, no change.
  - Commit message: the facts commit (`memory-facts-commit-message.md`) gains a body line counting
    agreements added/reaffirmed/flagged.

### 8.2 `/agreements [list] | add [--project] <text> | ack <id>... | drop <id>...` (engine)

Argument hint is the interface fact above.

- `list` (default): needs-human entries first, then the rest in file order; per entry three lines:
  `<id>  [<scope>] [<by>] broken x<n>` with a `NEEDS-HUMAN` marker when flagged; the text; `since
  <date>, last <date or never>`. Empty → info naming `/agreements add`.
- `add [--project] <text>`: person-authored. Validate text as in §8.1; a matching entry is
  re-attributed to `by: human` with the new text and scope, keeping n/since/last; else a new entry
  `by: human`, `n: 0`, `since: today`, no `last`, `status: active`.
- `ack <id>...`: each matching entry → `n: 0`, `status: active` (events stay as history; the
  mismatch check in `/memory doctor` must treat an acked entry as reset: record the ack as an
  `<!-- agreement-ack: <date> -->` line under the entry and count only events after the last ack).
- `drop <id>...`: remove matching entries with their event/ack lines.
- Ids that match nothing are reported; if none match → error, no commit.
- Every write: writer lock (wait ≤ 5 s), one commit with subject `agreements: <verb> <ids or "1
  agreement">` and trailer `Memory-Writer: person` (and `Memory-Session: <id>` when in a session),
  then the listing is printed after a line naming the short sha.
- Automation may never create, reword, ack or drop `by: human` entries except through this command
  (the facts lane only bumps `n`).
- No repo commit yet → error naming `/memfs init`.

### 8.3 Projection

Unchanged: needs-human ids are already projected (`engine_prompt.rs:150-160`), so the "awaiting
confirmation" list now drains when the person acks or drops.

### 8.4 Tests

- Facts reply with a `new` line → entry appended with `by: agent n: 1`, one event line, committed
  in the facts commit; same reply replayed → no change.
- Three reaffirms from three different user messages with threshold 3 → `needs-human`, flagged id
  reported once.
- `reaffirm` with unknown id → rejected, other records applied.
- At `max_items: 8` with 8 agent entries `n: 1` → the oldest is evicted; with all `n: 2` → refused.
- `/agreements ack <id>` → `n: 0`, `status: active`, an ack line, one commit; `/memory doctor`
  agreements check is ok afterwards.
- `/agreements drop a b` where only `a` exists → `a` removed, note that `b` matched nothing.
- `/agreements add` with `<!--` in text → error, no commit.
- `agreements.enabled: false` → the facts input lists none and agreement lines are ignored.

Real-surface check: in a session run `/agreements` and see the 20 existing needs-human items;
`/agreements ack <id>`; the next turn's projected header no longer lists that id.

---

## 9. `--omo-memory-mcp` legacy server (C11)

Today both `--memory-mcp` and `--omo-memory-mcp` start the mnemopi server
(`long_term_memory.rs:13`, `mcp.rs:444` `serverInfo.name: mnemopi`). External MCP configs that ran
`mhc --omo-memory-mcp` expected the git memory store.

Restore (implement): `--memory-mcp` stays mnemopi. `--omo-memory-mcp` serves the git engine over
stdio MCP (JSON-RPC 2.0, protocol `2024-11-05`, `initialize` / `tools/list` / `tools/call` /
`ping`), `serverInfo.name` = `omo-memory` (interface fact). Module `maho-memory/src/legacy_mcp.rs`;
`long_term_memory::run_mcp` dispatches on the flag.

- Identity: the cwd rule of `memory-engine.md` §2.1 (and `auto_identity`, §12); optional
  `--identity <id>` overrides (must be a safe id with an existing repo). Engine off (git missing) →
  every call returns an MCP error naming the reason.
- Tools (names and parameter names are interface facts; descriptions are new):
  - `memory_apply_patch` — parameters `input` (patch text, apply_patch envelope, required) and
    `reason` (commit subject, required); also accept `patch`/`message` as aliases. Same validation
    and commit as the in-session tool (`engine_tools::apply_patch`).
  - `memory` — parameter `command` ∈ `create | str_replace | insert | delete | rename |
    update_description` (required) and `reason` (required), plus per command: `create` →
    `file_path`, `description`, optional `file_text`; `str_replace` → `file_path`, `old_string`
    (must occur exactly once), `new_string`; `insert` → `file_path`, `insert_line` (1-based, 0 =
    top after frontmatter), `insert_text`; `delete` → `file_path`; `rename` → `old_path`,
    `new_path`; `update_description` → `file_path`, `description`. Paths relative to the repo or
    absolute inside it. Each command becomes one engine write with the same path, frontmatter,
    secret and soul rules as `memory_apply_patch` and one commit with subject `reason`. Unknown
    fields → error.
  - `memory_search` — as the in-session tool.
- Each result text says what changed (paths, short sha) or the validation error.

Tests: `initialize` returns `serverInfo.name == "omo-memory"`; `tools/list` names the three tools;
`memory` `create` of `notes/release.md` commits one file with the given description; `str_replace` with a
non-unique `old_string` → error, no commit; `memory_apply_patch` with `input`+`reason` commits;
`--memory-mcp` still answers `mnemopi`.

Real-surface check:
`printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' | mhc --omo-memory-mcp`
prints `omo-memory` and the three tool names.

---

## 10. Memory-repo skills (C13)

`seeds.rs:11` seeds `skills/memory-discipline/SKILL.md` and `memory_apply_patch` accepts
`skills/<slug>/SKILL.md`, but nothing exposes `<repo>/skills`.

Add a `ResourcesDiscover` handler in `MemoryExtension::register` (same shape as
`maho-skills/src/extension.rs:104-118`): when the engine is on, resolve the session's identity
(binding entry if present, else `identity_for(view, cwd)`), and if `<repo>/skills` exists return it
in `skill_paths` with scope `SourceScope::User`. Nothing when memory is disabled or the directory is
missing. Skills are read from the working tree (a committed skill and an uncommitted one both
appear; the loader's own validation applies).

Tests: given a store with `skills/memory-discipline/SKILL.md`, the discover event result contains
`<repo>/skills`; given `memory.enabled: false`, no result.

Real-surface check: start `mhc` here and open the skills list (`/skill` completion or the system
prompt skill list): `memory-discipline` is listed with its root under
`~/.omo/memory/agents/mhc-e1e16759/repo/skills`.

---

## 11. Memory cards and alerts (C14)

Register entry renderers with `ExtensionApi::register_entry_renderer`
(`maho-ext-api/src/types.rs:6860`) in `MemoryExtension::register` — for the types below, both for
entries this build appends and for entries in old session files (types and data keys are interface
facts; data is under the entry's `data`). Card layout: one glyph + title line, one "why" line, dim
detail line(s); collapsed shows title + why, expanded shows details. Unknown/invalid data → no
custom render (fall back to default).

| Entry type | When this build appends it | Data keys read | Card facts |
| --- | --- | --- | --- |
| `senpi-memory.reflection-launched` | the session launches a reflection/dream run (`launch_detached` call sites, `engine_session.rs:489,528,633`) | `runId, identity, trigger, category, model?, thinking?, conversationIds, backlogSteps, startedAt` | run started; run id; trigger (`step-count`, `compaction`, `manual`, `dream`); conversation count; category/model |
| `senpi-memory.reflection-completion` | a completion of a run this session launched is noticed (§11.1) | `runId, identity, category, model?, conversationIds, trigger, origin?, outcome, reason?, detail?, startedAt, finishedAt, durationMs?, mergedCommitSha?, filesChanged?, consecutiveFailures?` | outcome; files changed; commit short sha; duration (`<n>ms`, `<s.s>s`, `<m>m<ss>s`); failure reason |
| `senpi-memory.reflection-summary` | at session start when ≥ 2 completions since the last start were not shown | `count, failedCount, oldestISO, newestISO, dominantFingerprint` | N runs finished while away, M failed |
| `senpi-memory.health` | failure streak ≥ 3 and the last two failures share a fingerprint (reason+first detail line), once per session per fingerprint | `schemaVersion, identity, streak, fingerprint, lastReason, lastDetail?, sinceISO, recommendation` | reflection failing N runs in a row; reason; what to do (recommendation by reason: model unavailable → check `memory.reflection.category` model; timeout → raise `timeout_minutes`; merge conflict/parent dirty → commit or `/memfs diff`; sandbox unavailable → `reflection.sandbox: auto|off`) |
| `omo-memory:agreement-flagged` | §8.1 promotion | `id, text, n, by` | agreement keeps being broken; text and count; the two commands `/agreements ack <id>` and `/agreements drop <id>` |
| `omo-memory:soul-updated` | a commit touching `system/persona.md` when `memory.soul.edit_notice` is true | `sha, subject, affectedPaths` | persona changed; short sha; subject |
| `omo-kibitzer:nudged` | §6.2 | `version, nudges[{path,hint}], via?` | title `Aha moment!`; first hint; further hints and paths dimmed |
| `omo-kibitzer:gate` | §6.3 failures | `version, status, cause?, model?, category?, candidateCount, reason?, runId?, consecutiveFailures?, wake?` | advisor skipped/failed and why |
| `omo-kibitzer:unavailable` | §6.4 | `version, category, cause, missingProviders?` | advisor off: no model for category |
| `omo-kibitzer:recall` | (message type of §6.2; also legacy entries) | `paths` | stored memory recalled: paths |
| `senpi-memory.session-binding` | never (read-only legacy) | `identity` | hidden (render nothing) |

Data keys use camelCase as listed (interface fact for old sessions); new entries are written with
the same keys so one renderer serves both. `ReflectionTrigger` serializes as listed above;
`DreamOrigin` as `manual|pressure|idle|shutdown`.

### 11.1 Noticing completions

Runs execute detached (`memory-engine.md` §8.2), so the session learns about outcomes by reading
`runtime/reflection/completions/<run-id>.json` (`RunRecord`, `reflection.rs:114`). The session keeps
the set of run ids it launched (and run ids reserved by its `/reflect`/`/dream`). On
`before_agent_start`, `agent_settled` and while idle (a watcher on the completions directory via
the existing file-watch utilities, or a check at those two events only if no watcher is available),
each newly present record for a launched id appends one completion entry and, if the outcome is a
failure, re-evaluates the health alert. A notice (`ui.notify`) accompanies failures only.

### 11.2 Tests

- Renderer: given an old-session entry `senpi-memory.reflection-completion` with outcome `merged`,
  `filesChanged: 3`, `mergedCommitSha: "4e1c9a07b"`, the collapsed render contains `3 files` and
  `4e1c9a0`.
- Given a launched run whose completion file appears, exactly one completion entry is appended,
  even across two settles.
- Given three failed records with the same reason, one `senpi-memory.health` entry per session.
- Given `omo-kibitzer:nudged` with `version: 7` → default rendering (no custom card).
- Given `memory.soul.edit_notice: false`, no `omo-memory:soul-updated` entry.

Real-surface check: `/reflect` in a session; the transcript shows a "reflection started" card with
the run id, and after the run finishes and you send any prompt, a completion card with the outcome.

---

## 12. `memory.*` keys without a consumer (C15)

Every key below is in `schema.rs:455-591` and `config-keys.md`. All honour per-identity overrides
(`memory.agents.<id>.*`). After this work, update `memory-engine.md` §10 and
`docs/divergences.md` row `MEM-ENGINE` (`divergences.md:75`) so neither calls them inert.

| Key | Default | Behaviour | Section |
| --- | --- | --- | --- |
| `memory.auto_identity` | `path` | Identity derivation when `memory.agent` is `auto`. `path`: hash and slug come from the working directory itself (a linked worktree gets its own identity). `git`: a linked worktree resolves to its main checkout first (what HEAD does unconditionally today, `memory-engine.md` §2.1). Applies to the session identity, `mhc memory status`, `--omo-memory-mcp` and project scope (§6.5). | here |
| `memory.reflection.merge` | `auto` | `auto`: today's merge into the current branch. `integration`: the run commits on `memory-run/<run-id>` and is **not** merged; the branch and worktree commit stay, the run record outcome is `awaiting_merge` (new outcome value), and the completion card names the branch and that `git merge memory-run/<run-id>` in the repo applies it. `/memory doctor` lists unmerged run branches as warn. | here |
| `memory.reflection.max_concurrent_runs` | 1 | Machine-wide cap on reflection/dream runs executing at the same time (all identities): slot locks `<memory root>/reflection-slots/slot-<k>.lock`. `run-lane` that finds no free slot leaves the reservation active and exits 0; the next trigger or `run-lane` retries. | here |
| `memory.reflection.sandbox` | `auto` | §12.1 | §12.1 |
| `memory.nudge.enabled`, `.every_user_turns` | true, 10 | periodic save reminder | §7 |
| `memory.agreements.enabled`, `.needs_human_threshold`, `.max_items` | true, 3, 64 | agreements extraction | §8 |
| `memory.recall.category` | `quick` | advisor model category | §6.4 |
| `memory.recall.event_caps.{tool_args,result_head,assistant,prompt}` | 400, 600, 1500, 4000 | advisor event caps | §6.3 |
| `memory.recall.sidecar_max_tokens` | 48000 | advisor context reseed | §6.3 |
| `memory.recall.max_concurrent_wakes` | 2 | advisor machine-wide slots | §6.3 |
| `memory.recall.tool_budget` | 8 | advisor tool calls per wake | §6.3 |
| `memory.recall.query_expansion` | false | advisor search expansion field | §6.3 |
| `memory.project_scope.nudge`, `.recall` | true, true | project notes notice / candidates | §6.5 |

### 12.1 Reflection sandbox

Applies to the reflection/dream child started by `run-lane` (`memory-engine.md` §8.2 step 4) and to
the facts child when extraction is handed to `run-lane --facts-session`.

- `off`: run as today.
- `auto` / `required`: wrap the child in an OS sandbox that allows network, process creation and
  reading the whole filesystem, but writes only to: the run's worktree, the repository's git common
  dir (`repo/.git`, needed for worktree commits), the run directory
  `runtime/reflection/runs/<run-id>/` (payload, child session dir), the system temp dir via a
  private temp directory, and the child's own session state. Both children are whole `mhc -p`
  sessions: they take the auth store lock on `auth.json` itself, the `~/.omo/.migration.lock`
  migration lock, and write the usage ledger, the delegated-run inbox and logs. So the `~/.omo`
  home, the agent dir (also when `MAHO_CODING_AGENT_DIR` moves it elsewhere) and the user cache
  dir `<cache>/mhc` are writable (created when missing). Inside them the memory root, the agent's
  `extensions`/`skills`/`bin` dirs and an existing `omo.jsonc`/`omo.json` stay read-only;
  the run paths above are writable again inside the memory root. Linux: `bwrap` (read-only bind of
  `/`, then writable binds of the state dirs, read-only binds of the protected paths, writable binds
  of the run paths, in that order, `--dev /dev --proc /proc`, network shared). macOS:
  `sandbox-exec` with a generated profile that denies `file-write*` and then, in the same order
  (the last matching rule wins), allows the state dirs, denies the protected paths and allows the
  run paths. Every path is given as its real path, because `sandbox-exec` matches no other and
  `bwrap` cannot mount on a link. A symbolic link inside the writable directories that leads to a
  protected path (say `agent/skills` linked to a dotfiles folder) is read-only itself on macOS.
  `bwrap` cannot do that: `auto` protects only what the link leads to, `required` counts as
  unavailable and names the link. Other platforms: unavailable.
- Unavailable (tool missing, platform unsupported, or a run path cannot be granted): `auto` runs
  unsandboxed and records a warning in the run record (`detail`) and receipt; `required` does not
  start the child, outcome `failed`, reason `sandbox_unavailable`.
- The run record gains `sandboxed: true|false` (serialized `sandboxed`).

Tests: `sandbox: off` → no wrapper in the spawned argv (inject the spawner); `required` with no
`bwrap` on PATH (inject `which`) → outcome failed, reason `sandbox_unavailable`, no child spawned;
`auto` with no `bwrap` → child runs, record has the warning; Linux with `bwrap` (test gated on its
presence, otherwise reported as skipped-by-environment) → a child that tries to write `$HOME/escape.txt`
fails while writing in the worktree succeeds.

### 12.2 Other tests

- `auto_identity: path` with cwd a linked worktree `/w/feat` of `/w/main` → identity derived from
  `/w/feat`; `git` → from `/w/main`.
- `merge: integration` → after a successful run the main branch HEAD is unchanged,
  `memory-run/<id>` exists, record outcome `awaiting_merge`.
- `max_concurrent_runs: 1` with a live slot holder → `run-lane` exits 0 without executing; the
  reservation is still active.

Real-surface check: `mhc memory status` in a linked worktree shows a different identity with
`auto_identity: "path"` than with `"git"` (set in `.omo/omo.jsonc`).

---

## 13. Stale git hooks in existing stores (B11)

### 13.1 Observed state

27 of 275 live stores have `repo/.git/hooks/{pre-commit,commit-msg,post-commit}` written by the old
build. `pre-commit` and `commit-msg` start with a block that runs
`<absolute path to a versioned mhc> --memory-hook <stage> [<msgfile>]` when that file exists and
abort the commit on non-zero exit, followed by shell checks of frontmatter keys; another observed
form runs `<exe> --memory-supervisor --memory-hook <stage>`. `post-commit` pushes `main` to
`omo.memoryRepository.url` (§3.6) in the background. The engine bypasses hooks for its own commits
(`engine.rs:288`, `:520`), so only manual `git commit` in a store runs them; today `mhc
--memory-hook …` falls into normal argument parsing.

### 13.2 Entry behaviour (implement in `maho-cli/src/main.rs`, before any session setup)

Argv forms (interface facts, written in users' hook files):

- `mhc --memory-hook pre-commit`
- `mhc --memory-hook commit-msg <message-file>`
- either form preceded by `--memory-supervisor`.

Behaviour: never start a session, never read config beyond `memory.*`, exit within the git timeout.

- `pre-commit`: cwd is the repository. For every staged added/modified path (`git diff --cached
  --name-status -z`): reject names containing quotes, backslashes or control characters; reject
  non-regular files (symlinks, submodules); for `.md` files outside `skills/` run the engine's
  write validation (frontmatter parses, `description` present, no secret-like material via the
  `secret_scan` module, no duplicate frontmatter keys); for `skills/<slug>/SKILL.md` require
  frontmatter with `name` and `description`. Print one line per failure (path + reason) to stderr
  and exit 1; else exit 0.
- `commit-msg <file>`: exit 0 (no message rule remains). A missing file argument → exit 2 with a
  usage line.
- Unknown stage → exit 2 with a usage line. Not inside a git work tree → exit 0 (do not block).

### 13.3 Hook refresh

`/memfs repair` (§3.5) rewrites the three hooks (new content, own wording) to:

- `pre-commit`: run `<stable launcher> --memory-hook pre-commit` if that path exists, exit with its
  status; no embedded shell checks.
- `commit-msg`: no-op exit 0.
- `post-commit`: push `main` to `omo.memoryRepository.url` in the background when set, appending to
  `memory-repository-push.log` (same facts as §3.6); nothing when unset.

`<stable launcher>`: the install root's launcher when the running binary is inside a versioned
install (`native_update::install` knows the root), else the current executable path. Each file
carries one marker comment line naming mhc and `/memfs repair` so a later version can recognise
it. Engine `open` does not touch hooks; `/memory doctor` `hooks` check (§3.3) warns when a hook
references a missing executable and names `/memfs repair`.

### 13.4 Tests

- `mhc --memory-hook pre-commit` in a temp repo with a staged `notes/release.md` lacking `description` →
  exit 1, stderr names `notes/release.md`; with a valid file → exit 0; with `sk-proj-…` content → exit 1.
- `mhc --memory-supervisor --memory-hook commit-msg /tmp/msg` → exit 0, no session files created
  (sessions dir unchanged).
- `mhc --memory-hook bogus` → exit 2.
- After `/memfs repair`, a manual `git commit` in the store with an invalid note is refused by the
  new `pre-commit`; `post-commit` with no mirror does nothing.

Real-surface check: in `~/.omo/memory/agents/<id>/repo` of a store with old hooks, run
`git commit --allow-empty -m test`: it completes (or fails with a memory validation message) and
does not open an interactive mhc session.

---

## 14. Tips and docs this unblocks (for C16's owner)

Once §3-§7 land, these tips in `maho-interactive/src/tips/catalog/memory_tips.rs` are truthful
again because their `requires_command` exists: `memory.remember-command`, `memory.just-tell-it`,
`memory.search-command`, `memory.init-command`, `memory.people-command`,
`memory.sleeptime-command`, `memory.memfs-command`, `memory.repository-command`,
`memory.facts-command`, `memory.recompile-command`, `memory.aha-moment` (§6). `memory.doctor-command`
must be reworded to `/memory doctor` (§3.3). Update `memory-engine.md` §9-§10, `docs/divergences.md`
`MEM-ENGINE`, `memory-unwired-modules.md` (kibitzer no longer unwired), and
`memory-agreements.md:124-126` after implementation.

---

## 15. Items not restored as they were (recommendations)

| Item | Recommendation | Reason |
| --- | --- | --- |
| Memory `/doctor` as a top-level command | `/memory doctor` + summary in built-in `/doctor` (§3.3) | name now taken by a built-in |
| Old `/memory` (view only) | bare `/memory` shows the view when the engine is on; bank status moves to `/memory status` (unchanged) (§5) | both meanings have users |
| `/recompile` busting a compiled cache | resets notices and explains HEAD-only projection (§3.4) | HEAD re-projects every turn; no cache exists |
| `/init` "repository missing" test | "only the seed commit and untouched seeds" (§3.2) | the engine seeds stores on open |
| `record_agreement` as a tool in a tool-calling facts child | a `record_agreement` record kind in the facts JSONL reply (§8.1) | the HEAD facts lane is a one-shot completion with JSONL output, no tool loop; same name, same fields |
| Claim-receipt `provenance` frontmatter stamping and the `Omo-Writer`/`Omo-Session`/`Omo-Turn` trailers | not restored; new `Memory-Session`/`Memory-Turn`/`Memory-Writer` trailers only where §7/§8 need them; old trailers read for compatibility | provenance stamping belongs to B4 (claim receipts) — out of this spec |
| Skills-usage ledger shown in `/memfs status` | not restored | no producer in HEAD and no user-facing owner |
| Advisor `read`/`grep` file tools over the project | not restored; `memory` + `session_entries` + `nudge` only (§6.3) | the helper must not read arbitrary files; project notes reach it through project scope |
| Badge "dev install" detection via a package manifest stamp | release channel (§2) | HEAD packaging has no manifest stamp |

---

## Leak self-check

- [x] No fenced code block is Rust/TS/JS from the SUL tree; the only blocks are the footer value
      grammar and a shell command.
- [x] No sentence translates a SUL comment, doc comment or prompt; every model-facing text and
      notice is specified by required facts only.
- [x] Tables that list names (slash commands, subcommands, entry types and their data keys, config
      keys, git config key, hook argv, MCP tool/parameter names, backup directory pattern) are marked
      as interface facts; doctor check names and the sleeptime key list are user-visible/script-
      visible interface facts; limits that were constants internally are stated as this spec's own choices (after the
      2026-12-10 leak review: advisor 120 s, 16-event window, 8 candidates, 180-character hint,
      25 project notes, 4 projects; see the review section).
- [x] New identifiers are neutral (`recall_helper`, `save_reminder`, `project_scope`,
      `brand_badge`, `legacy_mcp`, `git_hooks`, `Memory-Session`/`Memory-Turn`/`Memory-Writer`,
      slot directories `recall-wake/`, `reflection-slots/`). Legacy names (`omo-kibitzer:*`,
      `omo-memory:*`, `senpi-memory.*`, `  omo-native`, `omo-memory` server name,
      `omo.memoryRepository.url`, `--omo-memory-mcp`, `--memory-hook`, `--memory-supervisor`) are
      kept only because sessions, configs, hooks or skills on users' machines use them.
- [x] OmO-original features are present by explicit owner decision (header), described from
      behaviour, not from code.

## Open questions

1. `memory.auto_identity` default: the schema says `path` (old behaviour, worktrees get their own
   identity), HEAD behaves as `git`. Recommendation: honour the schema default `path`; sessions that
   already bound a worktree to the main-checkout identity keep it through their binding entry, so
   only new sessions change. The alternative is to change the schema default to `git`.
2. `/doctor` clash: is `/memory doctor` acceptable, or should the built-in `/doctor` take a
   `memory` argument (`/doctor memory`)? Recommendation as written in §3.3.
3. `memory.reflection.merge: integration` had no recoverable product description; §12 defines it as
   "keep the run branch for a manual merge". Confirm, or drop `integration` from the schema.
4. Badge for `scripts/install-dev.sh` builds: they set `MHC_BUILD_VERSION`, so their channel is
   `release` and they show the star. If dev installs should show the cup, install-dev must set
   `MHC_RELEASE_CHANNEL=candidate` or a new `dev` stamp.
5. Advisor cost: every eligible tool result can start a model call on the `quick` category. The
   limits in §6.3 (one wake per turn plus one per 5 tool results, machine-wide slots) are this spec's
   choice; confirm or tighten before enabling by default.

## Leak review (2026-12-10)

Reviewer: clean-room spec reviewer (separate session from the writer). Compared against
`crates/omo/components/maho-omo-memory/src/**` (commands, kibitzer, status, project nudge, facts
agreement tool, owner memory) and `crates/omo/memory-core/src/**` in the pre-removal tree. Owner
exception applied: command words, flags, status keys, custom entry types and data keys, config keys,
git config key, file names and MCP names are interface facts.

| Checklist item | Result |
| --- | --- |
| No fenced code block from the SUL tree | pass (footer value grammar and a shell command only) |
| No translation/paraphrase of SUL comments, doc comments or prompts | **fixed**: (1) §3.1 `/remember` header facts restated the old request text clause by clause (choose the best file or create one, avoid duplicates, match formatting, confirm what and where); reduced to the required facts with an instruction to write fresh text. (2) §3.2 `/init` facts followed the old initialization prompt line by line (inspect first, persona/human file roles, `[[path]]` index files, durable not transient, extend not overwrite); rewritten as minimal facts; the "already initialized" notice is now facts only. (3) §6.1 and §6.3 helper instructions paraphrased the old helper contract rules ("only the nudge tool reaches the primary agent", "stay silent unless a stored memory would change what the primary agent does next"); rewritten as required behaviour in new wording. (4) §7 reminder facts paraphrased the old nudge metadata line ("user turns since your last memory save"); reworded. |
| No SUL constant table mirrored row-for-row unless marked | **fixed**: several internal tuning constants equalled the old values although the writer's self-check called them the spec's own choices: helper event window 20, wake wall time 90 s, backoff 1 s to 300 s, 3 failed wakes, hint cap 200, project notice 30 notes / 3 projects, agreement reply cap 32 lines / 16 KiB, people view 20 per section, footer width 60. Changed to 16, 120 s, 2 s to 10 min, 4, 180, 25 / 4, 40 / 20 KiB, 25, 64. The 240-character agreement text limit is kept and marked as an interface fact (existing `system/agreements.md` content). Config-key defaults (`event_caps`, `tool_budget`, `sidecar_max_tokens`, `max_concurrent_wakes`) are schema interface facts and unchanged. The doctor check names are kept as script-visible interface facts (`--json`). |
| No SUL test vectors reused as test values | **fixed**: `abcdef123`/`abcdef1` (old hooks/redact tests), `notes/a.md` (old helper-notice tests), `$HOME/x` (old path tests), `version: 2` as the unsupported-version case and `filesChanged: 2` / `2 files` (old notice tests) replaced with `4e1c9a07b`/`4e1c9a0`, `notes/release.md`, `$HOME/escape.txt`, `version: 7`, `filesChanged: 3` / `3 files`. |
| No proposed identifier is an OmO-internal name | **fixed**: the helper-only tool `session_entries` reused the old helper's internal tool name (not a user-visible interface); renamed `recent_activity`. Other proposals (`recall_helper`, `save_reminder`, `project_scope`, `brand_badge`, `legacy_mcp`, `git_hooks`, `Memory-*` trailers) are neutral. Agreement id and event-key derivations differ from the old ones (12 vs 10 hex; newline-joined vs JSON-array hashing). |
| OmO-original features | present by owner exception only (advisor/nudges, agreements, legacy MCP) |

Changes made: §3.1, §3.2, §6.1, §6.3, §7 wording; numeric internals in §1.1, §3.9, §6.3, §6.5,
§8.1; test values in §1.4/§3.9/§6.6/§11.2/§12.1/§9; helper tool renamed; writer self-check line
updated to the new values.
