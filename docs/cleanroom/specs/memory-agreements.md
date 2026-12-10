# Memory agreements and projection — behaviour spec (MIT clean room)

Phase 1, item 7, first slice of the memory clean room. This document describes the **behaviour** the
legacy `memory-core` (SUL) provides for standing agreements and for projecting memory into the
system prompt, so that `crates/maho-memory` can implement it from the contract instead of the code.
It is written from observed data and from the runtime's own user-visible output, not from SUL
source text.

Companion specs: `memory-format.md` (on-disk store layout, the importer's input).

## Sources this spec was written from

| Fact | Where it is stated / observed |
| --- | --- |
| Agreement blocks live at `<repo>/system/agreements.md` | live store `~/.omo/memory/agents/*/repo/system/agreements.md` |
| Block frontmatter is `description:` only | observed head of every `agreements.md` |
| 64 entries with `by: agent`, 43 `status: active`, 21 `status: needs…` | counted across all 269 identity repos |
| 86 `agreement-event` comment lines | counted the same way |
| Projection rules (which blocks reach the prompt, `expires`, `read_only`) | the runtime's own injected memory preamble, observable in any session |

## 1. Agreement entry

One agreement is one list item in `system/agreements.md`:

```
- [<scope>] <text> <!-- id: <hex12>; by: <author>; n: <count>; since: <date>; last: <date>; status: <status> -->
```

| Field | Shape | Meaning |
| --- | --- | --- |
| `scope` | `global` \| `project` | applies to every project, or only this repo |
| `text` | free text, one line | the agreement itself, in the person's words |
| `id` | 12 lowercase hex | stable id; new entries get a fresh one, existing ids never change |
| `by` | `agent` (observed) | who recorded it; treat as an open string, do not enumerate |
| `n` | integer ≥ 0 | how many times the agreement has been **broken** (0 on an entry a person added or acknowledged) |
| `since` | `YYYY-MM-DD` | first recording |
| `last` | `YYYY-MM-DD` | most recent break (not most recent edit); absent on an entry a person added until its first break |
| `status` | `active` \| `needs-human` | `needs-human` once `n` crosses the threshold (observed at `n ≥ 3` in every promotion, `n = 2` left `active`) |

Rules:

- The metadata comment is the only machine-readable part. A reader must not infer `n` or `status`
  from the prose.
- An entry keeps its line position; appending a new agreement is an addition at the end of its
  scope section, never a rewrite of the file.
- `n` increments only on an observed break. Editing the text (clarifying wording) does not change
  `n`, `since` or `last`.
- Promotion to `needs-human` is one-way within a session's lifetime: the agent must not continue
  past a breached agreement without asking. A human can reset it; the agent cannot.

## 2. Agreement events

Every break appends one line immediately after its entry:

```
<!-- agreement-event: <hex64> -->
```

- 86 events observed against 64 entries, so one entry can have many.
- The value is a 64-hex digest, unique per event; the spec does not require a particular preimage,
  only that equal events dedupe and different events differ.
- Events are append-only history. Never delete an event to decrement `n`; `n` counts events.
- A person's acknowledgement adds `<!-- agreement-ack: <date> -->` after the entry's event lines and
  resets `n` to 0. Events before the newest ack stay as history; only the events after it are counted
  against `n` in the cross-check.

## 3. Projection into the system prompt

The memory store is a git-backed Markdown tree. Only committed blocks are projected, and projection
happens at the start of a run, so a change made mid-run affects the next run.

### Which paths project and how

| Path | Projection |
| --- | --- |
| `system/persona.md` | verbatim body (frontmatter stripped) |
| `system/identity.md` | verbatim, optional; never seeded |
| `system/human.md` | verbatim in the person slot |
| `system/boundaries.md` | verbatim, in the boundaries slot |
| `system/self-aware.md` | verbatim, in the self-aware slot |
| any other `system/*.md` | wrapped as a nested section named after the file, body verbatim |
| everything outside `system/` (`notes/`, `reference/`, `people/`, `project/`, `skills/`) | **names only**, listed in an `external_projection` index; bodies are never injected |

### Frontmatter keys that change projection

| Key | Effect |
| --- | --- |
| `description` | required; shown in the `external_projection` listing and in the memory index |
| `expires` | UTC date or ISO instant; the block stops projecting after that instant with no rewrite needed |
| `read_only: "true"` | the block projects but rejects modification |

- Frontmatter is stripped from the projected body.
- A block with no `description` is not projected; it is a malformed block, not a silent default.
- `expires` is evaluated against the run's start time, not against each read.

## 4. What the MIT memory crate must provide

Minimum behaviour, in order of user impact:

1. **Parse** `system/agreements.md` into entries: scope, text, id, by, n, since, last, status.
   Unknown metadata keys and unknown `status` values are preserved, not rejected.
2. **Count** `agreement-event` lines per entry so `n` can be cross-checked against history; a
   mismatch is reported, never silently repaired.
3. **Project** the `system/` blocks into the prompt using the table above, honouring `expires` and
   `read_only`, and emitting the `external_projection` name index for everything else.
4. **Round-trip**: rewriting an untouched file must produce byte-identical output, so a memory
   commit diff shows only real changes.

Out of scope for this slice: recall ranking (already implemented in `recall.rs`), facts buckets,
reflection/dream runs, kibitzer. Those are separate specs.

## 5. Divergence notes

- The live stores disagree about which top-level directories are "memory content":
  `memfs/paths.rs::is_memory_content_path` allows `system | reference | people` plus
  `skills/<slug>/SKILL.md`, while `audit/audit.rs` also allows `notes`. **Neither lists `project/`**,
  yet 193 live files sit there. The importer reads the union; the clean room should state the union
  explicitly rather than inherit the mismatch.
- `by:` values other than `agent` were not observed. Treat the field as open.

## 6. Agreement mutation

This crate started as a reader and projection. It now also writes `system/agreements.md`, in two
places that share the pure functions in `agreements.rs` and commit under the memory writer lock
(behaviour: [memory-surface.md](memory-surface.md) §8):

- the facts lane applies `record_agreement` lines from the extraction reply (`Agreements::apply_agent`):
  a break is recorded once per source message (the event key is a digest of the agreement id, the
  session id and the message id), `n` reaching `memory.agreements.needs_human_threshold` promotes the
  entry to `needs-human`, and a full file evicts the oldest committed single-break agent entry. The
  guard from the reference stays: automation only bumps `n` and `last` of an entry the person wrote
  and never rewrites, acknowledges or drops it (only agent-authored entries may take new text);
- `/agreements add|ack|drop` (`agreements_command`) is the person's writer. `ack` resets the count and the
  status and records `<!-- agreement-ack: <date> -->` after the entry's event lines; the cross-check
  in `Agreement::history_mismatch` counts only the events after the newest ack, so an acknowledged
  entry is consistent. `drop` removes the entry with its event and ack lines. An entry the person
  adds has `n: 0` and no `last` field until its first break.
