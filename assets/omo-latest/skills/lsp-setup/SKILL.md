---
name: lsp-setup
description: "Configures a language server so editor/agent tooling (diagnostics, go-to-definition, references, rename) works. Use when a project needs an LSP installed or wired, or a 'no LSP server configured' error appears."
---

# LSP Setup

Configure the right Language Server for a project so mhc's LSP tools
(`lsp_diagnostics`, `lsp_goto_definition`, `lsp_find_references`, `lsp_symbols`,
`lsp_prepare_rename`, `lsp_rename`) actually work. This skill is an index: detect what a project needs, install the
server, write the config, then verify with a real roundtrip.

The list of servers mhc ships as **builtin** is the source of truth
(`BUILTIN_SERVERS` + `INSTALL_HINTS` in the `maho-lsp` crate). The per-language
references below mirror it.

---

## PHASE 0 — LANGUAGE GATE (run first)

Identify the language from the file extension, then **read the matching
reference before installing or configuring anything**.

| Extension(s) | Reference |
|---|---|
| `.ts .tsx .js .jsx .mjs .cjs .mts .cts .vue .svelte .astro` | `references/typescript/README.md` |
| `.py .pyi` | `references/python/README.md` |
| `.go` | `references/go/README.md` |
| `.rs` | `references/rust/README.md` |
| `.c .cpp .cc .cxx .h .hpp .hh .hxx` | `references/c-cpp/README.md` |
| `.java` | `references/java/README.md` |
| `.kt .kts` | `references/kotlin/README.md` |
| `.cs .razor .cshtml` | `references/csharp/README.md` |
| `.swift` | `references/swift/README.md` |
| `.rb .rake .gemspec .ru` | `references/ruby/README.md` |
| `.php` | `references/php/README.md` |
| `.dart` | `references/dart/README.md` |
| `.ex .exs` | `references/elixir/README.md` |
| `.zig .zon` | `references/zig/README.md` |
| `.lua` | `references/lua/README.md` |
| `.sh .bash .zsh .ksh` | `references/bash/README.md` |
| `.yaml .yml` | `references/yaml/README.md` |
| `.tf .tfvars` | `references/terraform/README.md` |
| `.hs .lhs` | `references/haskell/README.md` |
| `.jl` | `references/julia/README.md` |

---

## WORKFLOW — detect → install → configure → verify

### 1. Detect

Scan the project to see which languages are present and whether each server is
installed and configured:

```bash
bun scripts/detect-lsp.ts <projectDir>      # human report (default: cwd)
bun scripts/detect-lsp.ts <projectDir> --json
```

For each detected language it prints the builtin server id, the executable it
needs on `PATH`, whether that executable is installed, an install hint, and
whether a project config file already references it.

### 2. Install

Open `references/<language>/README.md` and run the install command for your OS.
Then confirm the executable resolves:

```bash
command -v <server-executable>   # e.g. typescript-language-server, gopls, rust-analyzer
```

### 3. Configure

Most builtin servers need **no config** — they are resolved automatically by
file extension. Write config only to: pick between competing servers, set a
`priority`, pass `initialization` options, override `extensions`, set `env`, or
`disable` a server.

mhc reads `lsp-client.json` files with one JSON shape:

- Project: `.omo/lsp-client.json` (also `.pi/lsp-client.json`) in the working directory
- User: `~/.omo/agent/lsp-client.json` and `~/.omo/lsp-client.json` (also `~/.pi/lsp-client.json`)

```jsonc
{
  "lsp": {
    "<server-id>": {
      "command": ["<bin>", "<args>"],   // optional for builtin ids (supplied automatically)
      "extensions": [".ext"],            // optional override
      "priority": 100,                    // higher wins when several servers match an extension
      "initialization": { },              // server-specific initializationOptions
      "env": { "KEY": "value" },          // optional; user config only
      "disabled": false                   // set true to turn a server off
    }
  }
}
```

Rules mhc enforces:

- A **project** config is part of the checkout, so its `command` and `env` are
  **ignored** (mhc reports the ignored entries once at startup). An entry whose
  id is a **builtin** server inherits `command` automatically — you only override
  `extensions` / `priority` / `initialization` / `disabled`. A non-builtin id in
  a project config has no usable `command` and is skipped.
- To define a **fully custom** (non-builtin) server with its own `command`, or to
  set `env`, put it in the **user** config (`~/.omo/agent/lsp-client.json` or
  `~/.omo/lsp-client.json`), where `command` + `extensions` are honored.
- Project entries win over user entries; both win over builtin defaults.

Each language reference gives a ready-to-paste snippet.

### 4. Verify

Run a real diagnostics roundtrip against a source file: call the
`lsp_diagnostics` tool on it. That spawns the server, opens the file and
requests diagnostics. A diagnostics answer (even an empty one) = the server
started and answered. A "not installed" or "no LSP server configured" error =
go back to step 2 or 3; other errors carry the server/startup message.

---

## Scripts

| Script | Purpose |
|---|---|
| `scripts/detect-lsp.ts` | Scan a directory; per detected language report server id, install status, install hint, config status. `--json` for machine output. |
| `scripts/lsp-server-table.ts` | Embedded snapshot of the primary builtin server per language (mirrors mhc's builtin server table). |

Run with [Bun](https://bun.sh): `curl -fsSL https://bun.sh/install | bash`.
