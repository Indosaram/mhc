# Provenance - maho-ulw-session

- **License**: MIT.
- **Method**: clean room (**C**). Written from the specification only.
- **Inputs used**:
  - `docs/cleanroom/specs/ulw-loop-and-continuation.md` §3 (B2 ulw-loop session hook, including the
    on-disk plan format of §2.4/§2.5 for the read-only plan reader) and §4 (B3 plan continuation
    over `.omo/boulder.json`).
  - `docs/cleanroom/specs/omo-regressions-decisions.md` (owner answers; Q2: the
    `OMO_ULW_LOOP_STEER: {...}` prompt directive is implemented).
  - The MIT code of this repository (extension API, `maho-ext-goal` goal store, `maho-ultrawork`).
- **Placement note**: the spec places these hooks in `crates/maho-ulw-loop`. That crate (the
  `mhc ulw-loop` CLI state machine) was written in parallel by another lane, so the hooks live here
  with their own read-only plan reader; steering directives are applied by running
  `mhc ulw-loop steer --proposals-json`, so the CLI stays the only writer of plan state.
- **Excluded**: no pre-removal source, history, audit report or review file was opened. Message
  texts (continuation prompts, reminders) are original wording carrying the facts the spec lists;
  tags and custom message types are interface facts kept verbatim.
