# Rust — LSP setup

- **Builtin server:** `rust` — `rust-analyzer`
- **Extensions:** `.rs`
- **Install hint:** `rustup component add rust-analyzer`

## Install

- **macOS:** `rustup component add rust-analyzer` (or `brew install rust-analyzer`)
- **Linux:** `rustup component add rust-analyzer`
- **Windows:** `rustup component add rust-analyzer`

The rustup component is the recommended path — it stays pinned to your toolchain.
`rust-analyzer` also needs the `rust-src` component to index the standard library
(`rustup component add rust-src`).

Confirm it resolves:

```bash
command -v rust-analyzer
```

## Configure

Builtin — usually NO config needed (auto-resolved by extension). Configure only to set priority, init options, override extensions, or disable. mhc reads it from the project `.omo/lsp-client.json` or the user `~/.omo/agent/lsp-client.json` (also `~/.omo/lsp-client.json`):

```json
{ "lsp": { "rust": { "priority": 100 } } }
```

For builtin ids in a PROJECT config, `command` is supplied automatically — only set `priority`/`initialization`/`extensions`/`disabled`. `command` and `env` in a project config are ignored, so a fully custom (non-builtin) server with its own `command`, and any `env`, must go in the USER config (`~/.omo/agent/lsp-client.json` or `~/.omo/lsp-client.json`).

### Initialization options (only if commonly needed)

None commonly required. To switch the check command to clippy:

```json
{ "lsp": { "rust": { "initialization": { "check": { "command": "clippy" } } } } }
```

## Alternatives

None — `rust-analyzer` is the official and sole Rust language server.

## Troubleshooting
- **PATH:** `rust-analyzer` must be on PATH; reopen shell after install. The rustup shim lives in `~/.cargo/bin`.
- **Exits while loading rust-src:** if rust-analyzer crashes during stdlib indexing, reinstall the source component:

  ```bash
  rustup component remove rust-src && rustup component add rust-src
  ```

- **No proc-macro / build script support:** ensure the project builds with `cargo check`; rust-analyzer reuses the same toolchain.

## Verify

Call the `lsp_diagnostics` tool on a source file (for example `path/to/file.rs`). A diagnostics answer, even an empty one, means the server started and answered.
