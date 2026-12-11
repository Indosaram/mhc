# Provenance — maho-config

- Method: **C** (clean room). Written from `docs/cleanroom/specs/config.md` and
  `docs/cleanroom/specs/config-keys.md` only, plus MIT code already in the tree
  (`maho-support`, `maho-core`, `maho-ext-api`, `maho-ext-config-reload`).
- Spec commit: 790aad31 (see `docs/cleanroom/provenance/phase1-env.txt` for the environment
  manifest of the implementing checkout).
- No SUL source (`crates/omo/**`, OmO/COMP checkouts, `assets/omo.schema.json`) was available
  in the implementing checkout.
- Decisions taken on the spec's open questions: the OpenCode import plan
  (`2026-07-opencode-config-unification`) is not implemented; `OCX_PROFILE` and
  `OPENCODE_CONFIG_DIR` are still read; the on-disk names (`~/.omo`, `omo.jsonc`, migration ids,
  lock and journal formats) and the hot-reload registration id `omo` are kept for compatibility.
- License: MIT.

## Unit config-keys-5152

- Method: **C** (clean room). Spec commit: 0be789b7 (`docs/cleanroom/specs/config-keys.md`,
  section "Delta (omo v5.1.52)", D1).
- Change: `memory.projection` defaults become `max_entries_per_directory = 0` and
  `max_bytes = 40960`; the `projection` object default carries both values. Tests added in
  `tests/load.rs` for every given/when/then case of D1 plus the invalid-value pruning case.
- No SUL source was opened.

## Unit config-keys-b (model_pad)

- Method: **C** (clean room). Spec: `docs/cleanroom/specs/config-keys.md`, "Delta (omo v5.1.52)"
  D2, copied at commit 0c0e537.
- Change: optional strict `model_pad.labels.{daily,geeky,normal,heavy}` (strings, no defaults),
  accepted at top level, in typed harness blocks and in profiles. Tests in `tests/load.rs`
  (`model_pad_*`, `file_without_model_pad_*`, `schema_model_pad_*`) follow D2's tests.
- No SUL source was opened.

## Unit exclude-models-union

- Method: **C** (clean room) for the design and the code; two readings of OmO-derived material are
  disclosed below. Spec: `docs/cleanroom/specs/config.md` §5, §9 and test cases 61-62,
  `docs/cleanroom/specs/config-keys.md`, `docs/cleanroom/specs/task-integration.md` §16.
- Change: `exclude_models` is merged as a union across layers into the view
  (`collect_exclude_models` in `src/skills.rs`, applied in `src/load.rs`), and the schema accepts it
  wherever a section may sit: the top level, the typed harness blocks, the profile bodies and the
  typed blocks inside them. Tests in `tests/load.rs`
  (`exclude_models_is_the_union_of_every_layer_in_first_seen_order`,
  `a_project_file_cannot_take_a_pattern_off_the_users_exclude_models`,
  `the_view_has_no_exclude_models_when_no_layer_sets_it`,
  `exclude_models_in_harness_blocks_and_profiles_joins_the_union`,
  `schema_accepts_exclude_models_in_every_section_container`).
- Design source: mhc's own `disabled_skills` union (`collect_union`, spec §9). Nothing else shaped it.
- OmO material opened, 1: while wording the divergence row `CFG-EXCLUDE-UNION` in
  `docs/divergences.md`, the implementer opened OmO's layered config merge in a local checkout,
  `~/code/oh-my-openagent` (v5.0.0-beta.9-43-g77f3067f15): `packages/omo-config-core/src/loader/merge.ts`
  and `packages/utils/src/config-merge.ts`, and saw a few lines of
  `packages/omo-opencode/src/plugin-config/config-merger.ts` in a search listing. It was read only to
  state in that row that OmO replaces arrays apart from a few named lists. Nothing was copied or
  adapted, no `SAFETY-DIVERGENCE` marker cites it, and that tree has no `exclude_models` handling, so
  it did not inform the design either.
- OmO material opened, 2: the schema widening follows the owner's instruction to accept
  `exclude_models` where `assets/omo.schema.json` allows it. That file is a projection of OmO's config
  schema (its generator was removed with the OmO composition root, see `tools/package-native.mjs`),
  and it was read for that placement only: an array of strings at the top level, in `[native]`,
  `[senpi]` and `[codex]`, and in the profile bodies with their three blocks. The earlier
  `USER_ONLY_KEYS` change also walked it once to list candidate key names; that list itself comes
  from `src/schema.rs` and from what consumes each key.
