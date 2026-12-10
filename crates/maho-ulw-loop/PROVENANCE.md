# Provenance

This crate is an MIT clean-room implementation (method C). It was written from the behaviour
specification `docs/cleanroom/specs/ulw-loop-and-continuation.md` (section 2, defect B1) and the
owner answers in `docs/cleanroom/specs/omo-regressions-decisions.md` (Q1-Q4), with no access to
the removed SUL implementation. Externally visible names (CLI words, flags, env names, JSON keys,
file paths, error codes) are interface facts taken verbatim from the spec; all code, messages and
tests are original.
