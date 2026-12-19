# Provenance — maho-memory

- License: MIT.
- Method: **P** (port of MIT originals) for the store, recall, MCP server and agent tools; **C**
  (clean-room, from the specs under `docs/cleanroom/specs/`) for the legacy importer
  (`src/legacy.rs`), which has no MIT original, and for the Phase 1-7 clean-room modules listed
  below, which reimplement behaviour of the SUL crate `crates/omo/memory-core` from its specs
  without copying its source.
- Origin (license verified as MIT before reading): `can1357/oh-my-pi` @
  `f59bbac3d56e8b485fef466388b1cb5be4b93123` (root LICENSE: MIT, Copyright 2025 Mario Zechner,
  2025-2026 Can Bölük, 2026 Stencil Labs, Inc.; `packages/mnemopi/package.json` `"license": "MIT"`,
  `packages/mnemopi/LICENSE` MIT).
  - `packages/mnemopi/src/core/beam/schema.ts` (`initBeam`), `core/triples.ts` (`initTriples`)
    → `src/schema.rs` (same tables, columns, defaults, FTS5 mirrors and triggers, for the subset
    used here);
  - `core/beam/store.ts` (`remember` with same-session duplicate merge, `get`, `updateWorking`,
    `forgetWorking`, `invalidate`, `getWorkingStats`, scratchpad, `exportToDict`,
    `importFromDict`), `core/triples.ts` (`TripleStore.add`/`query`), `db.ts` (pragmas),
    `util/ids.ts` (`sha256Hex16`, `generateId`, `stableMemoryId`), `util/datetime.ts`
    (`toUtcIso`) → `src/store.rs`;
  - `core/beam/recall.ts` (`recall`, `ftsRows`, `normalizeRanks`, `fetchCandidates`,
    `fallbackCandidates`, `scoreCandidate`, `dedupeResults`, `updateRecallCounts`,
    `clipRecallContent`, `recencyDecay`, `temporalBoost`, trust weights), `config.ts`
    (`normalizedRecallWeights`, veracity/tier weight defaults and `MNEMOPI_*_WEIGHT` overrides)
    → `src/recall.rs`;
  - `core/synonyms.ts` (`SYNONYM_GROUPS`, `getSynonyms`), `util/regex.ts` (`hasCjk`,
    `matchesWordForm`), tokenizer and relevance helpers of `core/beam/recall.ts` → `src/text.rs`;
  - `core/banks.ts` (`BankManager`) and `packages/coding-agent/src/mnemopi/config.ts`
    (`computeMnemopiBankScope`, `projectBank`, `projectBankSegment`, `sanitizeBankName`,
    `limitBankName`) → `src/banks.rs`;
  - `src/mcp-tools.ts` (schemas, argument coercion, result shapes) and `src/mcp-server.ts`
    (`handleJsonRpc`, `runStdio`) → `src/mcp.rs`;
  - `packages/coding-agent/src/tools/memory-retain.ts`, `tools/memory-recall.ts`,
    `prompts/tools/{retain,recall}.md`, `prompts/system/mnemopi-instructions.md`,
    `mnemopi/state.ts` (`beforeAgentStartPrompt`, `formatRecallBlock`, `mergeRecallResult`,
    `compareRecallResults`) → `src/extension.rs` (prompt texts adapted to mhc's tool names).
- Not ported: embeddings (fastembed / remote), vector and binary-vector indexes, polyphonic and
  enhanced recall, query cache, temporal parser, MMR and coverage diversification, LLM and
  heuristic extraction, consolidation (`sleep`), episodic degradation, annotations, entities,
  episodic graph, veracity consolidation, memoria tables, shared-surface DB, plugins, streaming,
  diagnostics, CLI; the coding-agent's automatic retain, `reflect`, recall persistence/resume
  change reports, Hindsight and other backends.
- No SUL source (`crates/omo/**`, including `memory-core` and `maho-omo-memory`; the omo-gated
  `maho-cli` memory modules `memory_runtime`, `recall_wiring`, `kibitzer_*`, `facts_child`) was
  opened **while writing the legacy importer or the MIT-original port above**. The legacy format
  spec was written from user docs and MIT call sites only (see the spec's source table).
- Tests were written for this crate; no upstream or OmO fixtures were reused.

## Phase 1-7 clean-room modules (method C)

- Scope: the modules this crate gained from the Phase 1-7 memory clean-room track, each described by
  a spec under `docs/cleanroom/specs/memory-*.md`.
- Method: **C** (clean-room). Each module was written from its spec plus the MIT tree. Behaviour was
  cross-checked by reading `crates/omo/memory-core` (SUL) as a **behaviour reference only** — what
  the observable contract is, not how it is expressed. No SUL source text was copied; these modules
  are a different shape from their references (flat module names rather than nested directories,
  different types, independently written fixtures).
- Where a reference's own architecture does not exist in this crate, the port stops and the spec
  records why, rather than recreating a module with no caller.
- Tests were written for this crate; no SUL or upstream fixtures were reused.

## Memory engine (method C)

- Unit: the git-backed memory engine. Method: **C** (clean-room) from
  `docs/cleanroom/specs/memory-engine.md` and the companion `memory-*` specs it names, plus this
  MIT tree. No SUL source (`crates/omo/**`, the removed `maho-cli` memory runtime modules, their
  git history) and no OmO checkout or binary was opened while writing it.
- Implemented in `src/engine.rs` (identity, session binding, store, git runner, writer lock,
  commit, push), `src/engine_prompt.rs` (projection, reminders), `src/engine_tools.rs`
  (`memory_apply_patch` on top of the MIT `maho-apply-patch` parser/applier,
  `memory_search`), `src/engine_recall.rs` (per-turn note recall), `src/facts_lane.rs`,
  `src/reflection_lane.rs`, `src/engine_session.rs` (event wiring, `/reflect`, `/dream`,
  `/memory engine`, `run-lane`), and the engine half of `src/extension.rs`. It wires the
  clean-room modules listed above instead of re-implementing them.
- Every model-facing text (prompt header, tool descriptions, extraction and reflection
  instructions, recall block) is this crate's own wording; the spec lists only the facts it carries.
- Seeds: the six seed bodies in `src/seeds.rs` were rewritten in new prose from the fact list of
  `memory-engine.md` §3.2. The earlier bodies, which came from a non-MIT source, were removed and
  nothing of them was kept; paths, frontmatter descriptions, `kind: person` and the skill header
  shape are unchanged.
- Tests were written for this crate (temporary directories, the real `git` binary, a fake model
  and a fake reflection child); no SUL or upstream fixtures were reused.

## Memory surface (method C)

- Units: C1-C8, C11, C13-C15 and B11 of `docs/cleanroom/specs/memory-surface.md`, with the owner
  answers in `docs/cleanroom/specs/omo-regressions-decisions.md`. Method: **C** (clean-room) from the
  spec and this MIT tree; no SUL source was opened.
- Implemented in `src/footer_status.rs` (§1), `src/commands/` and `src/mirror.rs` (§3),
  `src/memory_command.rs`, `src/memory_view.rs` and `src/memory_doctor.rs` (§3.3, §5, the one doctor
  behind `/memory doctor` and the built-in `/doctor` line), `src/run_scope.rs` (§4),
  `src/recall_helper.rs` and `src/project_scope.rs` (§6), `src/save_reminder.rs` (§7),
  `src/agreements.rs` and `src/agreements_command.rs` (§8), `src/legacy_mcp.rs` (§9), the skills
  discovery of `src/extension.rs` (§10), `src/cards.rs` (§11), `src/sandbox.rs`, the identity and slot
  helpers of `src/engine.rs` and the run scoping of `src/reflection_lane.rs` (§12), and
  `src/git_hooks.rs` (§13); the native badge (§2) is `maho-cli/src/cli/brand_badge.rs`. Every write path
  asks `src/write_guard.rs` (§0.4).
- Every notice, card and model-facing text is this crate's own wording carrying the facts the spec
  names; entry types and their data keys, config keys, command words, MCP names, git config keys and
  file names are interface facts kept verbatim. Tests are new given/when/then cases.

## memory-format-5152 (method C)

- Unit: `memory-format-5152`. Method: **C** (clean-room) from the `## Delta (omo v5.1.52,
  2026-10-30)` section of `docs/cleanroom/specs/memory-format.md` at spec commit `80074bfa`.
- Implemented in `src/legacy.rs` (`parse_expires`, `expiry_of`, `format_instant`, `import_at`,
  `ImportReport::expired_on_import`, `valid_until` and `metadata_json.expires` on imported rows)
  and `src/recall.rs` (`RecallOptions::valid_at`, the instant `valid_until` is checked against;
  defaults to the current clock). Only the spec and this MIT tree were used; no SUL or upstream
  source was opened. Each given/when/then case of the delta has a test in `src/legacy.rs`.

## Session role policy and owner-memory requests (method C)

- Units: C10 (memory side) and C9. Method: **C** (clean-room) from
  `docs/cleanroom/specs/session-policy.md` §4-§5 and §9-§12 with the owner answers in
  `docs/cleanroom/specs/omo-regressions-decisions.md`.
- Implemented in `src/write_guard.rs` (role from `session_context`, withheld writer tools, filesystem
  guard over the memory root and the mnemopi data directory, tool-call guard, memory command
  refusals) and `src/owner_requests.rs` (the `memory_receipts`/`memory_forget`/`memory_correct`
  requests, `owner-receipts.jsonl` and `suppressions.jsonl`), wired from `src/extension.rs` and
  `src/engine_session.rs`; the facts lane, the reflection merge and note recall honour the
  suppressions. Only the specs and this MIT tree were used; tests are new given/when/then cases.

## Reflection child launch flags (omo follow-ups)

- c2b4348d7 (reflection/dream child starts with `--no-skills`, `--no-prompt-templates`,
  `--no-context-files` and, unless its model may come from a user extension, `--no-extensions`;
  `src/reflection_lane.rs`) read omo `packages/omo-senpi/src/components/memory/worker/spawn-payload.ts`
  at tag v5.1.155, as the earlier b80f26c00 port of the memory-scoped child tools did.
