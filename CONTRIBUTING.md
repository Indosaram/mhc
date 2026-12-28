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

## Integration test targets

A crate with a `tests/main.rs` links one integration-test binary, and sets `autotests = false` so
cargo does not build a binary per file. A new integration test goes into the crate as a module that
`tests/main.rs` lists (`mod my_test;`); a file in `tests/` that is not listed there compiles into
nothing and its tests never run. Add a separate `[[test]]` target only when the test needs a process
of its own, for example because it replaces the process-wide stderr writer, changes the working
directory or swaps the global keybindings. Modules of one binary share a process under plain
`cargo test`, while nextest runs each test in a process of its own.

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
- Builtin skills live in `assets/omo-latest/skills` and carry mhc's own changes: list a change to a skill
  taken from upstream in [MIT-SKILLS.md](assets/omo-latest/MIT-SKILLS.md). `assets/omo-latest/manifest.json`
  records the size and sha256 of every shipped skill file. Update its entry when you change a file;
  otherwise `bun tools/package-native.mjs --self-test` and packaging fail.
- The skill script tests need Node.js and [uv](https://docs.astral.sh/uv/) besides Bun:
  `node --test tools/ulw-bench/skill-scripts.test.mjs`,
  `uv run --no-project --python 3.12 --with typer python -B tools/ulw-bench/skill_scripts_test.py`,
  `uv run --no-project --python 3.12 --with cryptography python -B tools/ulw-bench/cookie_scripts_test.py` and
  `bun test assets/omo-latest/skills/visual-qa/scripts`.
- TUI visual QA uses the script of the `visual-qa` skill (it needs `@xterm/headless`, which
  `bun install` in `tools/golden` provides):
  `bun assets/omo-latest/skills/visual-qa/scripts/tui-capture.mjs --title <surface> --command <cmd> --evidence-dir <dir>`.

## Commits

Conventional Commits with a crate scope, e.g. `fix(interactive): ...`, `docs(agents): ...`. One
verified change per commit.

## License

mhc is MIT. Contributions are accepted under the license of the directory they touch. See
[LICENSES/](LICENSES/) and [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md) for third-party notices.
