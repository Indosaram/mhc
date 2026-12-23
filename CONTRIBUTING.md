# Contributing to mhc

mhc is a file-for-file Rust port of [senpi](https://github.com/code-yeongyu/senpi) (MIT) paired with
clean-room MIT multi-agent orchestration ([docs/cleanroom/](docs/cleanroom/)) and MIT skills ([assets/omo-latest/MIT-SKILLS.md](assets/omo-latest/MIT-SKILLS.md)). Upstream revisions are
pinned in [PINS.md](PINS.md); the pinned behavior is the behavior of record. Agent-facing rules
live in [AGENTS.md](AGENTS.md) and the per-crate `AGENTS.md` files.

## Setup

- Rust 1.95.0 (`rust-toolchain.toml` selects it, with clippy and rustfmt).
- `protoc` on `PATH` (the `maho-ai` build script compiles vendored protobuf schemas).
- [Bun](https://bun.sh) for the scripts under `tools/`.
- [cargo-nextest](https://nexte.st) for tests.
- The real `ast-grep` program before running `maho-ast-grep` tests (see [install options](README.md#build-from-source)). [crates/maho-ast-grep/tests/real_program.rs](crates/maho-ast-grep/tests/real_program.rs) deliberately fails rather than skips when it is missing. `scripts/verify-local.sh` checks for it up front unless `--fast` is used.
- For golden fixtures and parity audits: senpi checked out at the pinned commit (`$SENPI_SRC`) and
  oh-my-openagent at its pinned commit (`$OMO_SRC`).

## Build, lint, test

```bash
cargo check --workspace
cargo clippy -p <crate> --all-targets -- -D warnings
cargo nextest run -p <crate>
cargo build --workspace --bins --release     # mhc, ast-grep-mcp, lsp-daemon, ...
```

The workspace lints (`unsafe_code = "forbid"`, `clippy::unwrap_used = "deny"`, ...) are set in the
root `Cargo.toml`; every new crate opts in with `[lints] workspace = true`. Tests must not skip,
sleep or poll: await the exact event with a bounded timeout. `scripts/verify-local.sh` runs
`cargo fmt --all --check`, workspace clippy with `-D warnings` for Linux and, when the
`x86_64-pc-windows-gnu` target and mingw-w64 gcc are installed, for Windows, and the whole nextest
suite on your own machine; GitHub Actions is disabled for this repository (see [AGENTS.md](AGENTS.md)).

## Porting rules

- One senpi TypeScript file maps to one Rust module, keeping names and order.
- Rendering keeps senpi's string/ANSI component model and differential renderer (crossterm only; no
  ratatui, no codex-rs).
- Extensions are native crates registered statically; there is no TypeScript bridge.
- Golden fixtures come only from `tools/golden` run against pinned senpi; never edit them by hand.
- Record what you ported in the crate's parity ledger: see [docs/parity.md](docs/parity.md).

## Packaging and QA

- `bun tools/package-native.mjs --binary target/release/mhc --output dist/mhc` stages an install,
  `--verify-only dist/mhc` checks it against its manifest (see the README).
- `tools/hg-v-*.mjs`, `tools/residual-qa.mjs` and `tools/qa/` are
  real-surface acceptance drivers against a built binary with an isolated `HOME`; each documents its
  usage in the file header.
- `assets/omo.schema.json` is the committed source of record for the published config schema. The
  generator that produced it was removed with the OmO composition root, so it is not regenerated in
  this repository; `bun tools/package-native.mjs --schema <path>` stages a replacement for a build
  that has one.
- TUI visual QA: the builtin skills (`ultrawork`, `visual-qa`, `ulw-loop`, `ulw-execute`) refer to
  `script/qa/web-terminal-visual-qa.mjs`. That script lives in the oh-my-openagent checkout, not in
  this repository (the skills under `assets/omo-latest` are byte-exact upstream copies), so run it as
  `bun "$OMO_SRC/script/qa/web-terminal-visual-qa.mjs" --title <surface> --command <cmd> --evidence-dir <dir>`.

## Commits

Conventional Commits with a crate scope, e.g. `fix(interactive): ...`, `docs(agents): ...`. One
verified change per commit.

## License

mhc is MIT. Contributions are accepted under the license of the directory they touch. See
[LICENSES/](LICENSES/) and [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md) for third-party notices.
