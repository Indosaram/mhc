# Provenance

This crate is an MIT clean-room implementation (method C). It was written from the behaviour
specification `docs/cleanroom/specs/ulw-loop-and-continuation.md` (section 2, defect B1) and the
owner answers in `docs/cleanroom/specs/omo-regressions-decisions.md`, with no access to the
removed SUL implementation:

- Q1 (`CODEX_GOAL_SNAPSHOT_ERROR` for an unusable driver snapshot) is in `driver` and `commands`.
- Q2 (the `OMO_ULW_LOOP_STEER` prompt directive) is in `steer::directive`; the session hook that
  feeds prompts to it is a separate unit.
- Q3 (`status` warns when passing evidence names an old git tree) is in `tree`.
- Q4 (the accepted `userModel` values of `steer`) is in `steer`.

Externally visible names (CLI words, flags, env names, JSON keys, file paths, error codes) are
interface facts taken verbatim from the spec; all code, messages and tests are original.
