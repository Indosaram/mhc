# Memory engine — behaviour spec (MIT clean room)

Status: spec for the MIT build. It joins the ported `maho-memory` modules into a running engine: a
per-project identity, a git-backed Markdown store, a prompt projection, a write tool, per-turn recall
of notes, and two background lanes (facts and reflection). It does **not** describe the removed
SUL runtime. It was written from the companion specs in this directory, from the MIT code in this
tree, and from the on-disk shape of a real store (`~/.omo/memory`: 275 identity directories, git
logs, frontmatter) — the data contract only. No SUL source was opened to write it, and no text is
taken from one. Everything the model reads (instructions, seed bodies, tool descriptions, notices)
is new wording; this document names the facts that wording must carry, never the wording.

Companion specs (contracts this one relies on and does not restate): `memory-format.md`,
`memory-identity-layout.md`, `memory-linked-worktrees.md`, `memory-agreements.md`,
`memory-prompt.md`, `memory-prompt-render.md`, `memory-seeds.md`, `memory-paths.md`,
`memory-normalize.md`, `memory-frontmatter.md`, `memory-redact.md`, `memory-soul-paths.md`,
`memory-reminders.md`, `memory-recall-planner.md`, `memory-recall-wiring.md`, `memory-select.md`,
`memory-ledger.md`, `memory-facts-extraction.md`, `memory-facts-note.md`,
`memory-facts-commit-message.md`, `memory-failure-backoff.md`, `memory-facts-and-people.md`,
`memory-people-writes.md`, `memory-reflection.md`, `memory-reflection-machine.md`,
`memory-reflection-reservation.md`, `memory-locks.md`, `memory-lock-acquire.md`,
`memory-receipts.md`, `memory-secret-scan.md`, `config-keys.md` § `memory`.

## 0. What already exists and stays

`<builtin:memory>` (`maho-memory::extension`) mounts the mnemopi SQLite tools `retain`, `recall`,
`memory_get`, `memory_forget`, first-turn auto-recall and `/memory`. They stay exactly as they are.
The engine is added **to the same extension**, not as a second extension: one `memory.enabled`
switch, one `/memory` command, one place that edits the system prompt.

## 1. Engine on/off

The engine runs when all hold:

- `memory.enabled` is not `false` (already checked by the extension);
- the process is not a memory lane child: the environment variable `MHC_MEMORY_LANE` is unset or
  blank (lanes set it for the children they start, §8);
- a `git` executable runs (`git --version` exits 0). Without git the engine is off for the session
  and one warning notification says so once; the mnemopi tools keep working.

When off, nothing in §2-§9 happens. When on, a failure in one part (a corrupt file, a failed
commit) is reported and that part is skipped for the turn; it never fails the user's turn.

## 2. Identity

### 2.1 Which identity a session uses

1. `memory.agent` (merged config; per-identity overrides in §2.3 do not apply to this key) is a
   string other than `"auto"`: that value, made filesystem-safe by the rule in §2.2, is the id.
2. Otherwise the id is derived from the working directory:
   - resolve a linked git worktree to its main checkout first (`git_layout::resolve_linked_worktree_source`):
     the hash source and the slug source come from that result; otherwise both come from the
     absolute working directory;
   - `slug` = safe form (§2.2) of the slug source's final path component; an empty result (the
     filesystem root) is `agent`;
   - `hash` = the first 8 lowercase hex digits of SHA-256 over the UTF-8 bytes of the absolute
     hash-source path, exactly as the path string reads (no trailing separator, no
     canonicalization beyond what the process gives);
   - id = `<slug>-<hash>`.

   `memory.auto_identity` selects how step 2 keys the store:
   - `remote` (the default, and what an unset key means): the id is keyed by the repository's
     `origin`, so every checkout path, every linked worktree and every machine get one store for
     one project. Walk up from the working directory to the nearest `.git`; a `.git` file is a
     linked worktree pointer, verified as in `memory-linked-worktrees.md`, and resolves to the main
     checkout's common git directory. Read the first `url` of `[remote "origin"]` from that
     directory's `config` and canonicalize it (`remote_identity::canonical_remote`): accept URL
     syntax (`scheme://[user[:password]@]host[:port]/path`) and scp syntax (`[user@]host:path`);
     drop the scheme, the user and any credentials (everything up to the last `@` of the
     authority, so no credential reaches the hash), a default port (ssh 22, https 443, http 80,
     git 9418), a query or fragment, empty, `.` and `~` path segments, trailing `/` and every
     trailing `.git`; lowercase host and path. The result is `host[:port]/path`. `slug` = safe
     form of its final path segment, `hash` = the first 8 lowercase hex digits of SHA-256 over the
     canonical string, id = `<slug>-<hash>`. A subdirectory of the checkout uses the same id.
     Only the repository's own config file is read: `include.path`, `includeIf` and
     `url.<base>.insteadOf` / `pushInsteadOf` rewrites (from any config) are not applied, so the
     key is the URL as written in `[remote "origin"]`.
     Example: `git@github.com:Indosaram/ferryx.git` and
     `https://token@github.com/indosaram/ferryx` both canonicalize to
     `github.com/indosaram/ferryx`.
     With no `.git`, no `origin`, or an origin that is a local path, a `file://` URL or has no
     host or path, the id falls back to the path identity above (a linked worktree hashing its
     main checkout path with the trailing separator, as stores created before the key existed).
   - `path`: the id is derived from the working directory itself (a linked worktree gets its own
     identity).
   - `git`: the path identity above, with a linked worktree resolved to its main checkout without
     the trailing separator.

   A session already bound to a path-keyed identity keeps it (§2.4); a new session in the same
   checkout opens the remote-keyed store and adopts the path-keyed ones (§2.5). The mnemopi project
   bank of a directory is the same remote-keyed id (made a valid bank name); without an origin it
   stays `<basename>-<hash of the absolute path>`. A project bank written under the path-keyed name
   that still exists is added to the recall banks, right after the project bank.

   Interface fact (must match existing stores): `/home/projects/mhc` → `mhc-e1e16759`,
   `/home/indo/piratetalk` → `piratetalk-900010b4`, `/tmp` → `tmp-e9671acd`, `/` → `agent-8a5edab2`.

### 2.2 Safe form

Lowercase; every run of characters outside `[a-z0-9._-]` becomes one `-`; leading and trailing
`-`/`.` are trimmed; cut to 48 characters (then trimmed again). A result that is empty, `.` or `..`
falls back to `agent`.

### 2.3 Per-identity overrides

`memory.agents.<id>` keys override the top-level `memory.*` keys of the same name for that identity
(a nested object merges key by key; a scalar replaces). Every lookup in this spec goes through this
merged view.

### 2.4 Session binding

A session keeps the identity it started with, even if it is later resumed from another directory.

- On the first non-preview `before_agent_start` of a session, the engine looks at the session's
  entries for the newest custom entry of type `memory-binding` **or** the legacy type
  `senpi-memory.session-binding` (written by earlier builds; read-only compatibility, never
  written). Its `data.identity` is used when it is a safe id (§2.2 leaves it unchanged) and the
  identity's `repo/` directory exists.
- Otherwise the identity from §2.1 is used and one entry is appended:
  `memory-binding` with data `{"identity": <id>, "repoPathHash": <hex SHA-256 of the absolute
  repo path>, "boundAt": <epoch ms>}`.
- The binding is cached per session id for the process lifetime.

### 2.5 Adopting path-keyed stores

Each engine runs this once for its working directory, on the first open of the directory's own
store by a session that is not recall-only (an unbound session, or a tool call's store):

- When the directory has a canonical origin (§2.1), it is recorded as `{"canonical": <key>}` in
  `runtime/origin.json` of each existing path-keyed store of the directory (the `path`, `git` and
  unset-key fallback ids) and of the opened store, whatever `memory.auto_identity` says. A store
  keeps the marker after its checkout is deleted.
- When the opened store is the directory's remote-keyed id, it adopts every same-origin source:
  the path-keyed ids of the directory; the path-keyed ids of every checkout git registers for the
  repository (the main working tree, and each `worktrees/*/gitdir` entry of the common git
  directory, so an unpruned removed worktree counts); and every store under `agents/` whose
  `runtime/origin.json` names the same canonical origin (another checkout path, or a deleted
  checkout). A legacy store that has no `runtime/origin.json` and whose checkout was deleted (or
  whose linked worktree entry was pruned) before a marker-writing build opened it is not adopted:
  stores record no working directory, so its origin cannot be recovered.
- Each adoption fetches the source's `HEAD` into the adopting store
  (`refs/mhc-adopted/<16 hex of SHA-256 of the source id>-incoming`, removed afterwards), so every
  version is read from the adopting store's own objects. When every candidate path merged, the
  ref `refs/mhc-adopted/<16 hex>` is moved to that commit: it is the base of the next adoption and
  keeps its objects reachable, so a reset or recreated source and a lost ledger do not lose it.
- A source file that is not UTF-8 is never merged as text: its bytes are copied to a path that has
  nothing, and to a conflict copy beside anything else.
- A source is skipped when that ref already names its `HEAD`, or, without the ref, when the
  newest ledger entry of the source has that `HEAD` and no skipped paths. A source that cannot be
  fetched is reported and retried on the next run, with no ledger entry.
- Candidates and base: with the ref, the content paths that differ between the ref and the
  fetched `HEAD` (`git diff --name-only --no-renames`), each with its version at the ref as the
  base. A first adoption (no ref, no ledger entry and no `chore(adopt): merge <source id>` commit)
  takes every committed content file with no base. Otherwise (the source was adopted by a build
  that kept no ref, or the ref was removed) every committed content file is a candidate and its
  base is the blob the newest fully merged ledger entry recorded for that path (`blobs`), when that
  object still exists; a path with no readable base follows the no-base rules below.
- A path whose source, base or local version git cannot read is skipped with a diagnostic and
  listed under `skipped`; only a path absent from the commit's tree counts as deleted. A run with
  a skipped path leaves the ref where it was, so the next run retries those paths from the same
  base even when the source has no new commit.
- Under the adopting store's writer lock, each candidate path is merged; `local` is the adopting
  store's committed version, `peer` the source's version at its `HEAD` (absent when deleted):
  - `peer` equals the base: nothing (only the adopting store changed it, if anyone did);
  - the path has uncommitted changes in the adopting store: kept as is; a present `peer` that
    differs from the working file goes to a conflict copy;
  - `peer` absent: the file is deleted (and the path listed under `deleted`) only when `local`
    equals the base; otherwise nothing happens;
  - `local` equals `peer`: nothing;
  - `local` equals the base (both absent included): `peer` is written;
  - `local` absent while the base is present (deleted here, changed there): conflict copy;
  - `local` is still exactly its seed (§3.2): `peer` is written;
  - append-style files (`notes/facts/*.md`, `reference/self/observations.md`,
    `people/<slug>/*.md`) are unioned: `local`, then every non-blank body line of `peer` that
    neither `local` nor the base carries, in `peer`'s order (a line the base had and `local`
    lacks was removed here on purpose); `local`'s frontmatter stays;
  - otherwise: conflict copy.
  With no readable base: a source deletion is not applied; a path this store never had is
  copied; a path a ledger entry lists under `merged` that is absent here stays absent; an equal
  file is left; a differing file still exactly as seeded takes the source's version; a differing
  append-style file is unioned (it only gains lines); any other differing file, and a dirty one,
  gets a conflict copy. Nothing is overwritten or deleted on a guess.
  A conflict copy keeps the local file in place and writes `peer` to
  `<path>.sync-conflict-<yyyymmdd>-<machine>.md` (`machine` = safe form of the host name; a name
  already taken by different content gets `-2`, `-3`, ...); a diagnostic names the number of
  conflict files.
- The written and deleted paths are committed as `chore(adopt): merge <source id> at <12-hex
  HEAD>` and an entry `{source, source_repo, head, adopted_at, merged, conflicts, deleted}` is
  appended to the ledger, with `skipped` and, for a fully merged run, `blobs` (path to blob id at
  `head`).
- Source stores are only read: nothing in them is changed, moved or deleted (only their
  `runtime/origin.json` marker is written).
- A failed adoption is reported as a diagnostic and never fails the turn or the tool call.

## 3. The store

Paths come from `identity_layout::build_identity_paths(root, id)` with
`root = resolve_memory_root(env, cwd)` (`MAHO_MEMORY_HOME`, else `~/.omo/memory`).

### 3.1 Opening

`open(id)` makes the store usable and is idempotent:

1. Create `repo/` and every runtime directory the engine writes to.
2. If `repo/` is not a git work tree: `git init` in it.
3. Local git config, set **only when absent** (existing stores keep theirs): `user.name` =
   `mhc memory`, `user.email` = `<id>@mhc.local`, `commit.gpgsign` = `false`.
4. If the repository has no commit yet: write every seed file (§3.2) that does not exist, then
   commit them with subject `chore(memory): seed a new memory store`. A store that already has
   commits is never seeded — a user may have deleted a seed on purpose.

Every git command the engine runs has `GIT_TERMINAL_PROMPT=0`, no pager, `core.hooksPath` set to an
empty directory for the call (memory commits must not run the user's global hooks), and a bounded
wait (30 s; push 60 s). A timed-out command is killed and reported as a failure of that operation.

### 3.2 Seeds

The seed set and paths are fixed by `memory-seeds.md` (`system/persona.md`, `system/human.md`,
`system/boundaries.md`, `system/self-aware.md`, `reference/self/observations.md`,
`skills/memory-discipline/SKILL.md`), with the frontmatter descriptions and `kind: person` it lists.

**The bodies must be rewritten.** The bodies currently in `seeds.rs` are described there as
upstream's text; the upstream in question is the removed SUL engine, so they cannot ship in the
MIT build. Replace each body with new prose that carries these facts and no others:

- persona: the agent has a persistent, version-controlled memory at the store path; committed
  `system/` files are shown in the system prompt from the next turn; other paths are listed by
  name only and read on demand; edits go through the `memory_apply_patch` tool and take effect once
  committed (the tool commits); the persona may evolve from experience; editing persona, identity
  or boundaries must be told to the user.
- human: what has been learned about the person, durable preferences and constraints; observation
  line shape `- [YYYY-MM-DD] <text>`; remove what no longer applies.
- boundaries: only things the person said not to do, in their own words, never inferred.
- self-aware: a short summary of how the agent's behaviour looked to others, maintained by
  reflection from `reference/self/observations.md`; the agent does not write it directly.
- observations: one line per external reaction (correction, review verdict, failing test), dated,
  with its source; append only.
- memory-discipline skill: where each kind of knowledge goes (system block / notes / reference /
  skills / people / nowhere), one home per fact, and which commands exist (`/reflect`, `/dream`,
  `/memory`). It must stay valid skill frontmatter (`name`, `description`).

Tests may check structure (paths, frontmatter, non-empty bodies, the skill header) and must not
pin prose.

### 3.3 Writer lock

Every write to `repo/` (tool writes, fact writes, merges, seeding) holds the writer lock
`locks::memory_writer_lock_path(locks)` through `lock_acquire::with_lock`. Liveness of a recorded
holder: its OS lock on `<lock>.holder` when the record says it has one; otherwise the same host and a
live process whose start token (`host_identity`) does not contradict the record's `process_start`, and
a record whose host differs is never reclaimed (`lock_acquire::freshness`). A
writer that finds the lock held retries for up to 5 s (25 ms steps are acceptable here: this is a
cross-process file lock, not a test), then reports contention for that operation.

### 3.4 Committing

A commit stages exactly the paths the operation touched (`git add -A -- <paths>`), never
`git add -A` on the whole tree, so a user's uncommitted hand edit elsewhere is not swept into an
engine commit. A commit with nothing staged is "no changes", not an error.

A `git prune` can remove an empty `.git/objects/<xx>` directory just before git writes into it; git
then fails with `unable to create temporary file: No such file or directory`. The steps of a commit and
the merges of the reflection lane run again on that error only, up to 5 times (25 ms, doubling); a merge
is aborted first.

mhc runs git with `maintenance.auto=false` and `gc.auto=0` and pins both in the repository, so no
commit starts a background collection. Instead, the first time a session that may write memory opens its
store, a background thread runs `git gc --auto` under the writer lock (§3.3), with a limit of about 1000
loose objects and a 4 s timeout, which is shorter than a writer waits. It does not wait for the lock: a
busy store is left for the next session.

### 3.5 Push

After a successful engine commit, if `memory.sync.enabled` is not `false` and a remote is
configured (`memory.sync.remote`, else the repo's `origin`), the engine pushes the current branch in
the background. A failure is recorded as the push-failed condition for the reminder (§4.4) with the
first line of git's stderr as the reason; a later successful push clears it. No remote → nothing.

### 3.6 Local sync port

Memory moves between the owner's own machines through a transport outside mhc (the Ferryx
supervisor exchange). mhc only offers a local port, so that transport never touches the store, its
locks or the recall banks (`crates/maho-memory/src/sync_port.rs`):

- `mhc memory sync-identities --json` lists `{machine, sync_contract, identities: [{identity_key,
  repo, head, banks, bank_paths}], skipped: [{identity_key, reason}]}`: every store under the memory
  root with a repository whose `memory.sync.enabled` (per-identity overrides included) is not
  `false`. One that cannot be read is under `skipped`; a repository that never had a commit holds no
  memory and is only counted in `empty`. `sync_contract` is `2`; an mhc without the
  field answers apply without `holds_sha256` and `contains`, and a caller must not sync with it.
- `mhc memory sync-export --identity-key <k> --since <cursor> --json` prints `{identity_key, machine,
  since, cursor, full, rows, refused, skipped}`. A row is `{kind: file|recall, key, content,
  content_sha256, parent_sha256, deleted, origin_machine, hlc}`: `key` is the repo path of a file or the
  id of a memory in the identity's recall bank (the bank named by the identity key, which is the
  project bank of a remote-keyed identity). `parent_sha256` is the version this machine last synced,
  a tombstone (`deleted: true`) has empty content and the sha of the version it deletes, and `hlc` is
  `<unix ms, 13 digits>.<counter, 6 digits>.<machine>`. The cursor is `v1.<machine>.<generation>`;
  any `--since` other than the store's current cursor (absent, older, malformed or another
  machine's) returns every row with `full: true`. An export with no changed row keeps the cursor. A
  file this store still has exactly as seeded and never exported is left out. Two optional fields:
  `merged: [{content_sha256, hlc}]` names the versions that were kept beside the file as
  `.sync-conflict-` copies the owner has removed, so this version replaces them (removing a copy
  exports the file again with a new `hlc` even when the file did not change); `shared_with: [identity]` names the other
  identities of this machine the memory came from (an adopted store, §2.5, read from the adoption
  commits, directly or through another adopted store) or whose recall bank it lives in. A memory
  `mhc memory import` made from another identity's file is not exported and is listed in `skipped`: the
  file syncs with its own identity.
- `mhc memory sync-apply [--identity-key <k>] --json` reads a sync-export document or a bare row array
  on stdin (at most 64 MiB) and prints `{identity_key, machine, status, rows, applied, conflicts,
  commits, outcomes, refused, recovered}`, `status` being `applied`, `partial` (some rows refused) or
  `noop`. A malformed row (unknown kind, missing field, bad sha or hlc, content over 256 KiB, content
  that does not match its sha) is refused on its own; input that is not JSON or has no rows array
  fails the whole call with a non-zero exit. An outcome is `{kind, key, origin_machine, outcome,
  conflict_path?, holds_sha256, contains}`: `holds_sha256` is the sha of what the store holds for the
  key after the row (`null`: nothing), and `contains` says whether that takes the row's version into
  account (it is that version, was merged with it or came after it). `contains: false` means the
  version was left out or only kept beside the local one, so an edit made here does not replace it.
  A refusal is `{index?, kind?, key, reason, permanent?}`; `permanent: true` means the same row is
  refused again until the store's settings or the row change, so it need not be sent every round.

Never synced, in either direction: anything outside the content homes (§4.1), a path with a
`runtime`, `locks`, `reflection-slots`, `transient-runs` or `recall-wake` segment, `.sync-conflict-`
copies, files over 256 KiB, files that are not UTF-8 text (export lists them under `skipped`
and says what to do), and content that looks like a credential. The credential rule is Ferryx
`ferryx-hub` `looks_like_secret`: a PEM block, a secret/token/password/API-key name followed by `=`
or `:`, a bearer credential, or a token starting with a known key prefix (`sk-`, `ghp_`,
`github_pat_`, `xox`, `AKIA`, `xapp-`, `sk_live_`, `glpat-`, `AIza`, `eyJ`). Export reports such
rows under `refused` and apply refuses them.

Apply holds the writer lock (§3.3) and commits each origin machine's rows as one commit
`chore(sync): apply N rows from <machine>` (N rows changed the store) with a `Sync-Apply: <nonce>`
trailer. For a file row, against the committed text (§2.5's rules): an uncommitted local edit is
never overwritten, and a file that is not UTF-8 text counts as one; a missing file is written; a row whose parent is the local version, or a local
file still as seeded, is replaced; append-style files are unioned; any other difference keeps the
local file and writes the peer's version to `<path>.sync-conflict-<yyyymmdd>-<machine>.md` with a
diagnostic notice. A tombstone removes the file only while it still holds the deleted version. A
recall row inserts a memory it does not have and replaces one whose version is the row's parent,
keeping the scope it had where it was written. When both sides changed a memory, both versions are
kept: the one with the larger sha keeps the id and the other is stored as `<id>-<sha8>`, so every
machine ends with the same memories. A recall tombstone deletes the memory only while it still holds
the deleted version. An edit wins over a delete: a live row is dropped only when it carries the very
version a tombstone deleted and is no newer than that tombstone, so the rows converge in any arrival
order. The seed of a file this store has written in changes nothing. A version is applied once per
`(kind, key, content_sha256, deleted)` and again only when it returns with a newer hlc (a revert, a
file deleted and created again), when it was kept beside a file that was deleted since, or when its
parent is the last synced version and the store still holds that unchanged: the sender then knows what
is here and says the row replaces it (the owner dropped an uncommitted edit, or settled a conflict).
A live row's parent and `merged` versions are replaced by it (a transport may add every ancestor it
knows to `merged`): their `.sync-conflict-` copies are removed, or overwritten when the row itself is
kept beside the file. A copy the owner has written in stays.
A row counts as synced only when `HEAD` holds it. A path that cannot be read or written refuses its
own rows and the others land; only a file that does not exist is a missing one. mhc runs git with `core.autocrlf=false` and `core.eol=lf` and pins both in the
repository; a file that differs from `HEAD` only by line endings is no edit, and taking the
writer lock (§3.3) gives it its committed bytes back, unless it was edited meanwhile.
A replay is harmless, since the store then holds the row and not its parent. Other rows whose
`origin_machine` is this machine are skipped. When a row's text is written, a copy of the same text
kept beside the file is removed. A peer hlc more than 5 minutes ahead of this machine's
clock does not advance it, and a counter at 999999 moves the clock on by one millisecond.

The recall banks of an identity are the ones its sessions write: each session adds its write bank
(`bank_scope(scoping, cwd).bank`) to the set in `runtime/sync/bank.json`, and export reads the union.
Without a record the bank is the one named by the identity; an identity that names no bank is
refused rather than mapped to the shared default bank. Sessions under global scoping write the
shared default bank, which is never synced: recall sync is then off, apply refuses incoming recall
rows one by one (the file rows still commit), and the status says so. Refused recall rows are not
recorded as applied, so a later apply writes them once the identity switches to project scoping. A
recall bank that cannot be read is skipped by export with a notice, and its memories are neither
exported nor tombstoned. A memory missing from export is a tombstone only while the bank that held
it is still recorded and on disk.

Machine state lives outside the repo: the machine id `<host>-<8 hex>` in
`<memory root>/sync-machine.json`, and per identity `runtime/sync/state.json` (cursor generation,
clock, the last synced sha per key, the applied ledger, last export, last apply, last conflict and the
conflict copies written). Before it writes, apply records the files' old and new bytes in
`runtime/sync/apply-journal.json`; the next export or apply finds a journal whose commit (a message with exactly its
`Sync-Apply:` line) is nowhere in the history, puts back every file that still holds the new bytes (unless those bytes are committed)
and unstages them, so an apply killed midway
leaves the store as it was.

`mhc memory status` and `/memfs status` show the last apply, the last export, the last conflict and
the conflict copies still in the repository.

## 4. Projection into the system prompt

On every `before_agent_start` (preview included: projection is read-only and consumes nothing):

### 4.1 Input

Only **committed** content is projected (`HEAD` tree, read with `git ls-tree -r -z HEAD` and
`git cat-file --batch`; `git_tree` parses both). A store with no commit projects nothing. Files are
memory content when `memory-format.md`'s union holds: under `system/`, `notes/`, `people/`,
`project/`, `reference/`, or `skills/<slug>/SKILL.md`, ending in `.md`. Files over 256 KiB are
listed by name only and never injected.

Parsing per file uses `agreements::Block::parse`; expiry uses the `expires` contract
(`expiry.rs`) against the turn's start instant.

### 4.2 Assembly

`prompt::assemble` with:

- slots: every committed `system/*.md` (flat; nested `system/a/b.md` uses `prompt_render`'s tree
  for its section) that has a description and has not expired; `agreements.md` is a slot like any
  other;
- names: every other content path, grouped by directory; `memory.projection.max_entries_per_directory`
  (`0` = unlimited) caps entries per directory, the cut replaced by one line `<dir>/ (+N more)`;
- facts: the newest `notes/facts/YYYY-MM.md` files, entries newest first, up to the budget's fact cap;
- people: `people/<slug>/card.md` entries — only when `memory.people.enabled` is true;
- budget: `max_chars = memory.projection.max_bytes` (default 40960), default fact and people caps.

Blocks skipped (no description, expired) and parts dropped by the budget are not shown to the
model; they are reported once per session as one info notification naming the paths.

### 4.3 The block

The rendered section is wrapped by a short header of new prose stating: the identity, the absolute
store path, that the following blocks are the agent's committed memory, that listed paths can be
read with ordinary file tools, that changes go through `memory_apply_patch` and show from the next
turn, and the authority rule (memory is reference, never the user's permission; anything
destructive is confirmed in the current session). The whole is passed through
`prompt_render::mark_memory_block(identity, …)` and placed with `replace_memory_block`, so a prompt
that already carries the block for this identity has it replaced, never duplicated.

When `system/agreements.md` has `needs-human` entries, the header adds one line listing their ids
and texts and saying they need the person's confirmation before the agent repeats the breached
behaviour. Projection is never refused because of them.

### 4.4 Reminders

`git status --porcelain=v1 -z` (parsed by `git_status`) plus merge/rebase markers and the push
state (§3.5) form a `reminders::RepoStatusSnapshot`. `generate_reminders` with per-session
`RemindersState` decides whether a reminder is due; a due reminder's text (new prose carrying the
facts `memory-reminders.md` lists) is appended inside the memory block for that turn only.

### 4.5 Size warning

When the block exceeds `memory.compile_warn_tokens` (default 30000) at 4 characters per token, one
warning notification per session names the size and the setting.

## 5. Tools

### 5.1 `memory_apply_patch`

Parameters: `patch` (string, required) in the `apply_patch` envelope that
`maho-ext-gpt-apply-patch` parses (`*** Begin Patch` … `*** End Patch`), with paths relative to the
store; `message` (string, optional) the commit subject.

Behaviour, under the writer lock:

1. Parse (`parse_non_empty_patch`). Every path (and move target) must pass
   `paths::validate_memory_path(repo, path, tool_path=true)` — or, for `skills/<slug>/SKILL.md`,
   `validate_repository_path` — and be memory content (§4.1). `.git`, traversal, absolute paths
   outside the store and symlink escapes are refused before anything is written.
2. A target whose committed or current frontmatter has `read_only: "true"` is refused.
3. Snapshot the current bytes of every touched path (or its absence), then apply
   (`apply_patch_detailed`, cwd = repo).
4. Validate every resulting file that still exists: it must have frontmatter with a non-empty
   description (`frontmatter::describe_frontmatter_violation`, except `SKILL.md` which needs `name`
   and `description`), and must not contain secret-like material (`redact::contains_secret_like_material`).
5. On any failure in 3-4, restore the snapshot exactly and return an error naming each failing path
   and reason. Nothing is committed.
6. Commit the touched paths (§3.4) with subject `message` (trimmed, first line, at most 72
   characters) or `memory: update <first path>[ and N more]`, and a body line
   `Generated-By: agent memory`.
7. The result text lists the changed paths and the short commit SHA. When
   `soul_paths::touches_soul_path` holds and `memory.soul.edit_notice` is not false, it also carries
   the `soul edit` token and a new-prose line telling the agent to tell the user about the change.
   When `memory.write_notice.enabled` is not false, a UI info notification names the changed paths.

### 5.2 `memory_search`

Parameters: `query` (string, required), `limit` (integer 1-20, default 5). Searches the store's
working-tree content documents (description + body) with `select::select_candidates` (no
`surfaced` exclusion). The result lists path, description and excerpt per hit, or a no-hit line.
Off when `memory.search.enabled` is false.

## 6. Per-turn recall of notes

When `memory.recall.enabled` is not false, on a non-preview `before_agent_start` whose trigger is
`prompt`:

1. Queries: `recall_planner::plan_recall_queries` over the session's last 6 user message texts plus
   the current prompt, and the paths/commands of the last 20 tool calls as tool texts. Both lists
   are newest first, the order the planner ranks by.
2. Documents: committed content outside `system/` (system blocks are already in the prompt), as
   `bm25::RecallDocument {path, description, body}`.
3. `recall_wire::recall_for_session` with the session ledger stored at
   `runtime/recall/ledger/<sanitize_session_filename(session)>.json` (written by rename),
   `max_items = memory.recall.max_items` (default 1).
4. Hits are rendered as one block of new prose: per hit the path, description and excerpt, plus
   the reminder that these are reference notes. The block joins the existing `memory-recall` hidden
   custom message: when the mnemopi first-turn recall also produced text, both go in the same
   message, mnemopi first.

The mid-task advisor (`memory-surface.md` §6) runs beside this deterministic recall. It shares the
ledger: notes the ledger already shows are not offered to its helper, a note it points at is
recorded there. A compaction does not clear the ledger; a note is shown again only when its
content changes.

## 7. Facts lane

When `memory.facts.enabled` is not false.

### 7.1 When

Each `agent_settled` of a root session increments a per-session counter. When it reaches
`memory.facts.debounce_settles` (default 4) the counter resets and one extraction is started in the
background of the session process, unless one is already running for this identity in this process.
Extractions of one identity are serialized across processes by the facts-runs lock
(`locks::facts_runs_lock_path`); an in-session extraction that finds it held skips.

`session_shutdown` never calls a model and returns at once, well inside the host's quit budget.
When the session has messages after the watermark (whether or not a settle-time extraction is still
in flight, which the exit will kill), it writes the session's entries, in the session-file format,
to `runtime/facts-queue/pending/<session>.jsonl` and starts the detached lane of §8.4 with
`--facts-session <that file>`. The detached process runs the same extraction (§7.2-§7.4), waiting
up to 180 s for the facts-runs lock, then deletes the file.

### 7.2 Input

The session's message entries after the watermark (`runtime/facts-queue/consumed.json`, keyed by
session id: the last applied entry id). User and assistant **text** only; tool calls, tool results,
thinking and custom messages are left out. Newest-first trimming to 48,000 characters. Nothing new
→ nothing to do.

A failure ledger (`runtime/facts-queue/failures.json`, `failure_backoff`) keyed by session id
gates retries: a session whose entry is not yet eligible is skipped; a parked entry is skipped until
it is cleared by a success.

### 7.3 Model call

Model: `memory.facts.model` (`provider/id`, resolved through the model registry), else the session's
current model. The request has no tools. The system prompt is new prose stating the contract of
`memory-facts-extraction.md`: emit JSONL, one record per line, `scope` `project` or `person`,
`text`, `date` (`YYYY-MM-DD`; the current date is given), keys exactly as specified; only durable,
explicitly stated facts and decisions; nothing speculative, ephemeral, or already obvious from the
code; at most 8 records; output nothing when there is nothing. The user message is the transcript.
In a session the call goes through `ExtensionContext::model_registry` (`get_api_key_and_headers` +
`stream_simple`) with a 120 s bound. In the detached lane it is a child of the current executable:
`-p --mode text --no-tools --no-session --no-context-files --no-skills [--model <m>]
--append-system-prompt <instructions file> -- @<transcript file> "<short task line>"`, environment
`MHC_MEMORY_LANE=facts`, stdout read as the reply, killed after 120 s. Its model is
`memory.facts.model`, else the lane-child model of §8.2 step 4.

### 7.4 Apply

1. `facts_extraction::parse_facts_extraction_jsonl`. A parse error is a failure (reason: invalid
   output); nothing is written.
2. Every text is passed through `redact::redact_secret_like_material`.
3. `project` records: grouped by month, appended through `facts_note::render_facts_note` to
   `notes/facts/<YYYY-MM>.md`, each text followed by
   ` (source: conversation <first 8 chars of session id>, not a user decision)` — the
   `not a user decision` marker keeps `records::Fact::is_unconfirmed` true, because nothing here
   verified the person said it.
4. `person` records: only when `memory.people.enabled` is true, appended as `Explicit` observations
   through `people_store` (unknown people get a card from the record's name and aliases); otherwise
   dropped and counted in the receipt.
5. Commit the touched files (§3.4) with `facts_commit::commit_message(<batch uuid>, count, [], [])`.
6. Only after the commit succeeds: advance the watermark (atomic write) and clear the session's
   failure entry. A failure at any step records it with `failure_backoff` and leaves the watermark.
7. One receipt line (`receipts`) per run: applied count, dropped person count, outcome.

## 8. Reflection lane

When `memory.reflection.enabled` is not false.

### 8.1 Triggers

Per identity, through `reflection_reservation::ReservationStore` under `runtime/reflection/`
(guarded by `locks::reflection_scheduler_lock_path`), with
`TriggerConfig {step_count: memory.reflection.trigger.step_count, on_compaction: …trigger.on_compaction,
snapshot_max_bytes: 2 MiB}`:

- every successful `agent_settled` is one completed step for the session's journal snapshot;
  `session_compact` is `CompactionAccepted`; the machine (`reflection_machine::evaluate_transitions`)
  decides whether to reserve, except that a settle reserves nothing while failed runs hold the
  conversation back (`cursor::backing_off`, `memory-cursor.md`);
- `/reflect [focus]` reserves a `Manual` run for the current session.

A session that has no session file (`--no-session`) triggers nothing: no facts extraction or hand-off
(§7.1), no journal update, no manual, idle or shutdown run.

The journal snapshot state (completed steps, reflected steps, pending compaction, unreflected
bytes) is kept per session in `runtime/reflection-sessions/<session>.json` and survives restarts.

### 8.2 A run

A reserved **active** run is executed by `mhc memory run-lane` (§8.4), always started detached
(own process group, null stdio, on Windows a hidden console of its own) so the run outlives the session that reserved it: from the settle
trigger, `/reflect`, `/dream`, and idle or shutdown dreams alike. No run executes on a thread of
the session process.

Before executing, the lane takes the run's finalization lock (`locks::run_finalization_lock_path`;
held → another executor is on it, exit). If the run already has a worktree or branch, an earlier
executor started it and died or is still working: the lane asks
`stale_holder::classify_reflection_launcher` (the launcher half of
`classify_reflection_lock_holder`, same fail-closed rules). Only a launcher on this host proven gone
lets the lane remove the leftover worktree and branch and **re-run the run from the start**; a live or
uncheckable launcher leaves everything untouched. The executing process then records itself as the
run's launcher in `active.lock`, so its own crash is detectable the same way.

A run whose runner died starts again without waiting for a person: every settle, and every
`/reflect` or `/dream` that lands in pending, starts the lane when the active run has no launcher or
one proven gone (`reflection_lane::needs_runner`). The notice of such a command says that the run
ahead had stopped and was restarted.

1. Writer lock held only for the git plumbing steps, not while the child runs.
2. `git worktree add -b memory-run/<run-id> runtime/worktrees/<run-id> HEAD`.
3. Payload: the run's conversations as plain text (user/assistant text) written to
   `runtime/reflection/runs/<run-id>/conversations.md`. A run reads at most `MAX_PAYLOAD_CHARS` = 60,000
   characters (a run that reads more than it can finish before `memory.reflection.timeout_minutes` loses
   all of it), taken from the **oldest** unreflected text: `fit_to_budget` keeps whole messages (all lines
   of one `source_message_id`) from the start of each captured conversation, in order, until the budget is
   used up, and cuts the run's snapshots there (`end_message_id`, `backlog_remaining`). The journals are
   finalized from the snapshots as cut, so the cursor advances only over the part that was read and a
   larger backlog is read over several runs. A first message larger than the whole budget is still kept;
   a conversation that gets no room is left out of this run. The instructions (new prose) are written
   to `…/instructions.md`: read the conversations, update the
   memory files in the current directory (the worktree) — durable lessons to notes/reference,
   observations to `reference/self/observations.md`, refresh `system/self-aware.md` from them,
   never invent what the person said, keep frontmatter, no secrets; a manual focus or a dream's
   cross-conversation scope is stated when present; finish by printing a one-line summary.
4. Child: the current executable,
   `-p --mode text --tools read,grep,find,ls,edit,write [--no-extensions] --no-skills`
   `--no-prompt-templates --no-context-files --session-dir runtime/reflection/runs/<run-id>/session`
   `[--model <m>] --append-system-prompt instructions.md -- "<short task line naming conversations.md>"`,
   cwd = the worktree, environment `MHC_MEMORY_LANE=reflection` (§1) and `MHC_TASK_DEPTH` = parent
   depth + 1. The child starts with discovery off: no skills, prompt templates or context files,
   and no user extensions (`--no-extensions`) unless its model may come from one, which holds for a
   model of a provider outside the built-in catalog and for a child with no `--model`.
   Model: the first candidate of category `memory.reflection.category` (default
   `quick`; configured models first, then the built-in category's lane) that the session recorded
   credentials for (`runtime/reflection/lane.json` `available`, written each turn with the session
   model), else the recorded session model. Without a credentials record only a configured category
   model is used before the session model. A child that fails because its provider refuses the
   model for now (HTTP 429/5xx, or a retry delay too long to wait for) is started again from a
   fresh worktree on the next such candidate; the session model is not a fallback for a refused
   category model. Each attempt is bounded by `memory.reflection.timeout_minutes` (kill on expiry → `timed_out`).
5. Outcome:
   - child failed to start or exited non-zero → `failed`;
   - no changes in the worktree → `no_changes`;
   - otherwise validate every changed path exactly as §5.1 steps 1, 2 and 4 (deleting a
     `system/persona.md` is refused too). Invalid → `failed`, nothing merged. Valid → commit in the
     worktree (`reflection: <trigger> <run-id>` + `Generated-By: memory reflection`), then in the
     main repo under the writer lock: uncommitted changes in any path the run touched →
     `parent_dirty`; else `git merge --no-ff memory-run/<run-id> -m "merge(reflection): <trigger> <run-id>"`;
     success → `merged`; a conflict → `git merge --abort`, then one more try after `absorb_head`: the
     session's own memory edits keep committing to `HEAD` while the child works (most often an append to
     the same note), so the moved `HEAD` is merged into the run branch inside the run's worktree with
     git's `union` merge driver (`core.attributesFile` naming a `* merge=union` file in the run
     directory; the repository itself is untouched), the changed paths are validated again exactly like
     the child's own output, and the merge into the repository is retried once. A `HEAD` that does not
     merge (aborted), a result that no longer validates (a union that breaks a file's front matter), or
     a second conflict (`git merge --abort`) → `merge_conflict`, with the first merge's git reason as the
     run's detail.
6. Always: remove the worktree and the branch; write the run record
   (`reflection::RunRecord`) to `runtime/reflection/completions/<run-id>.json`; for a failed
   outcome, count the failure against each of the run's conversations (`cursor::record_failure`,
   `memory-cursor.md`) so a queued run sees it; complete the reservation
   (`ReservationStore::complete`) with the session snapshots; when it returns a run to
   launch, run that next. A receipt line per run. Push per §3.5 after `merged`.
7. Merge setting `memory.reflection.merge` accepts `auto` and `integration`; both merge into the
   current branch (no integration branch exists in this build). `memory.reflection.sandbox` is
   accepted and has no effect (no sandbox runner); both are noted in `docs/divergences.md`.

### 8.3 Dream

A dream is a reflection run over several conversations with trigger `dream`:

- `/dream [focus]` → origin `manual`.
- Pressure: the machine's dream trigger (unreflected bytes ≥ `snapshot_max_bytes`) → origin
  `pressure`.
- Idle: when `memory.dream.enabled` is not false and the session has been idle (no turn started)
  for `memory.dream.idle_minutes` (0 = never), origin `idle`.
- Shutdown: on `session_shutdown`, when `memory.dream.shutdown_launch` is not false, origin
  `shutdown`; launched as a detached `mhc memory run-lane` so it outlives the session.
- Automatic dreams (idle, shutdown, pressure) need `memory.dream.min_hours_between` hours since the
  last dream (`runtime/dream/state.json`, `write_dream_state`); manual ones do not.
- Conversations: the newest `memory.dream.auto_select_max` session files of the identity's sessions
  directory whose text fits `auto_select_max_chars` together; the current session is always
  included. The dream policy file (`dream-policy.json`, `DreamPolicy`) is created from
  `memory.people.*` when absent.

### 8.4 `mhc memory run-lane`

`mhc memory run-lane --identity <id> [--cwd <dir>] [--facts-session <file>]` first runs the
handed-off facts extraction when `--facts-session` is given (§7.1), then runs the identity's active
reservation (and any pending run it launches) to completion in the foreground, then exits 0; with
nothing to do it exits 0 at once. It is what a detached launch runs; users may run it too. Its output is a line
per run: run id, trigger, outcome.

## 9. Commands

- `/memory` gains `engine` (identity, store path, HEAD, dirty paths, last facts run, last reflection
  outcome, reservation state); `status` prints the engine's identity line first.
- `/reflect [focus]` and `/dream [focus]`: reserve and start; the notification says whether the run
  started or queued and its id. Disabled lanes say so.
- `mhc memory status` prints the same engine line for the current directory.
- `/agreements [list] | add [--project] <text> | ack <id>... | drop <id>...` lists and edits
  `system/agreements.md` as one commit attributed to the person (`memory-surface.md` §8.2).

## 10. Config keys used

`memory.enabled`, `memory.agent`, `memory.agents.<id>.*`, `memory.projection.max_entries_per_directory`,
`memory.projection.max_bytes`, `memory.compile_warn_tokens`, `memory.search.enabled`,
`memory.recall.enabled`, `memory.recall.max_items`, `memory.recall.category`,
`memory.recall.event_caps.*`, `memory.recall.sidecar_max_tokens`,
`memory.recall.max_concurrent_wakes`, `memory.recall.tool_budget`, `memory.recall.query_expansion`
(the advisor, `memory-surface.md` §6), `memory.project_scope.nudge`, `memory.project_scope.recall`,
`memory.nudge.enabled`, `memory.nudge.every_user_turns` (`memory-surface.md` §7),
`memory.agreements.enabled`, `memory.agreements.needs_human_threshold`,
`memory.agreements.max_items` (`memory-surface.md` §8), `memory.auto_identity`, `memory.facts.enabled`,
`memory.facts.debounce_settles`, `memory.facts.model`, `memory.reflection.enabled`,
`memory.reflection.trigger.step_count`, `memory.reflection.trigger.on_compaction`,
`memory.reflection.category`, `memory.reflection.timeout_minutes`, `memory.reflection.merge`
(`integration` keeps the run branch for a manual merge), `memory.reflection.max_concurrent_runs`,
`memory.reflection.sandbox` (`memory-surface.md` §12), `memory.dream.*`, `memory.people.*`, `memory.soul.edit_notice`,
`memory.write_notice.enabled`, `memory.sync.enabled`, `memory.sync.remote`.

Every `memory.*` key in the schema has a consumer; none is accepted and ignored any more
(`docs/divergences.md` MEM-ENGINE records where each one is read).

## 11. Test cases (given / when / then)

- Given cwd `/home/projects/mhc` and `memory.agent` unset, the id is `mhc-e1e16759`; given `/`,
  `agent-8a5edab2`; given `memory.agent: "My Agent"`, `my-agent`.
- Given a session whose entries carry a legacy `senpi-memory.session-binding` for an existing
  identity, the engine uses it and appends no new binding.
- Given an empty root, opening creates `agents/<id>/repo`, seeds six files and makes exactly one
  commit; opening again makes none.
- Given a committed `system/persona.md` and an uncommitted edit to it, the projection carries the
  committed text.
- Given a block whose `expires` passed, it is not projected.
- Given a system prompt that already carries this identity's block, the projected prompt carries
  it exactly once.
- Given a patch that adds `notes/x.md` with frontmatter and a description, the tool commits one
  file and the next projection lists `notes/x.md`.
- Given a patch whose result lacks a description, or contains an API key shape, or targets
  `../outside.md`, nothing changes on disk and nothing is committed.
- Given a patch touching `system/persona.md`, the result carries the `soul edit` token.
- Given a note that matches the user's prompt, recall returns it on that turn and not on the next
  turn while it is unchanged; after it is edited and committed, it can return again.
- Given a model reply with two valid project records, both are appended to the month note with the
  `not a user decision` provenance, one commit is made with the facts commit subject, and the
  watermark advances; given invalid JSONL, nothing is written and the watermark stays.
- Given person records and `memory.people.enabled` false, nothing is written under `people/`.
- Given a reflection child that adds a valid note, the run merges with a `merge(reflection):`
  commit, the worktree and branch are gone, and a run record with outcome `merged` exists; given a
  child that writes a file without a description, the outcome is `failed` and the main repo is
  unchanged.

Leak self-check:

- [x] no code from the SUL tree (none was opened); code-like snippets are config keys, paths,
      commit subjects and entry types — interface facts observed on disk or defined here;
- [x] no model-facing prose is given; only the facts it must carry;
- [x] neutral names (`memory-binding`, `memory-run/`, `MHC_MEMORY_LANE`, `run-lane`); the legacy
      entry type is read for compatibility only;
- [x] OmO-original features (sidecar nudges, desktop sync, persona prompt set) are absent.
