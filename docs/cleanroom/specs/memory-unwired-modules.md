# Unwired modules in `maho-memory`

`maho-memory` has 98 source files (97 modules plus `lib.rs`; `recall_order.rs` is a `#[path]`
submodule of `recall`). After the memory engine of [memory-engine.md](memory-engine.md) and the
advisor, save reminder, sandbox and agreements command of [memory-surface.md](memory-surface.md)
were wired, **72 are reachable** from a real entry point (`lib.rs` and `recall_order` included) and
**26 are not**. Those 26 hold 8,375 lines and 404 unit tests that no user can reach. Before the
engine the split was 22 reachable and 64 unreachable (24,798 lines).

The entry points are `extension` (which now mounts the engine), `store`, `recall`, `legacy`,
`mcp`, `reflection` **and the paths `maho-cli` itself reaches into the crate** —
`banks`, `retention`, `session_provider`/`transcript_search` (`mhc memory search-sessions`),
`identity_layout`, `engine` (`mhc memory status`) and `engine_session` (`mhc memory run-lane`).

This file exists so that unwired surface stops reading as progress. A module is listed here because
it is *deliberately* not wired yet, with the reason. Nothing here is a completed feature.

Reachability was measured by parsing `use crate::…` trees (groups expanded, nested lists included)
**and** fully-qualified expression paths such as `crate::expiry::parse_expiry_instant(…)`, dropping
`#[cfg(test)]` bodies so a module used only by its own tests counts as unreachable, then closing
transitively from the entry points above. Both halves are required: a `use`-only parser reports wired
modules as orphans. Re-running the same measurement on the pre-engine tree reproduces its 22/64 split,
which is how this revision checked the method before trusting the new numbers.

## Wired by the memory engine

The engine (`engine`, `engine_prompt`, `engine_tools`, `engine_recall`, `engine_session`,
`facts_lane`, `reflection_lane`) is the producer most of the earlier clusters were waiting for. It
now reaches: `agreements`, `bm25`, `cursor`, `english_stem`, `fact_display`, `facts_commit`,
`facts_extraction`, `facts_failures_schema`, `facts_note`, `facts_queue`, `failure_backoff`,
`git_layout`, `git_status`, `git_tree`, `host_identity`, `identity_layout`, `ledger`,
`lock_acquire`, `lock_record`, `locks`, `paths`, `people_store`, `prompt`, `prompt_render`,
`random_ids`, `recall_planner`, `recall_strategy`, `recall_wire`, `receipts`, `records`,
`reflection_machine`, `reflection_reservation`, `reminders`, `seeds`, `select`, `soul_paths` and
`stale_holder`.

## Wired by the advisor, the save reminder and the agreements command

`recall_helper` (the mid-task advisor, [memory-surface.md](memory-surface.md) §6), `project_scope`
(§6.5), `save_reminder` (§7), `sandbox` (§12.1) and `agreements_command` (§8.2) are new modules
reached from `extension` and `engine_session`. They also reach three modules the earlier revision
of this file listed: `kibitzer` (holding and delivering the advisor's hints), `recall_gate` (hint
admission) and, through it, `recall_render` (the hint length limit).

## Still unwired

| tests | modules | why not wired |
|---:|---|---|
| 86 | `facts_anchor`, `facts_parked`, `facts_queue_scan`, `facts_schema`, `failure_selection`, `payload_cap` | the multi-batch facts queue (claims, anchors, parked ranges, payload caps). The engine's facts lane is one in-process extraction per session with a watermark (`facts_queue::Consumed`) and `failure_backoff`; it has no queue of batches for these to manage. |
| 23 | `facts_abort`, `facts_batch_range` | aborting and ranging queued batches — same missing queue. |
| 35 | `facts_person_routing`, `person_index` | routing facts to people by an index; the lane matches people by name through `people_store::PeopleBook::find_by_name`. |
| 20 | `consent` | needs a UI consent surface the engine does not have. |
| 63 | `reflection_completion`, `completion_repair`, `description_preflight`, `orphan_sweep` | repairing a finished run's output and reclaiming leftovers of killed runs. The lane validates and merges or rejects whole, and always removes its own worktree and branch; repair and sweep are not specified for it. |
| 29 | `secret_scan_records` | history-wide secret scan of git objects; the engine checks each written file with `redact` instead. |
| 15 | `journal` | the transcript journal; the lane reads session entries directly and keeps per-conversation state in `runtime/reflection-sessions/`. |
| 19 | `bm25_store`, `project_corpus` | a persisted BM25 index and project corpus; recall ranks the committed notes in memory per turn. |
| 47 | `audit`, `broken_links` | corpus audit; no command runs it yet. |
| 12 | `git_encoding` | path encoding helpers; the engine reads git with `-z`/`core.quotePath` and `git_status`. |
| 55 | `errno_code`, `fs_resilience`, `lookalike_keys`, `frontmatter_entries` | defensive filesystem and frontmatter plumbing the engine's writes do not route through. |

Every one of the 26 unwired modules appears in a row above. Test counts are measured per module from
its `#[cfg(test)]` block.

## Open decision

Whether the remaining 26 are wired (a batch facts queue, run repair, audit command) or deleted is
still open. Nothing here should be counted as shipped until a caller exists.
