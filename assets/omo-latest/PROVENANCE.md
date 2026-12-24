# `assets/omo-latest` — provenance note

The full L-IF-2 authoring receipt lives at **`authoring/assets.md`** (the required receipt path).
This file records only the overlay-side provenance.

| Item | Value |
| --- | --- |
| Overlay | `assets/omo-latest` (repository-owned latest skill assets) |
| Bytes taken from | `/home/indo/T9-Mac/maho-code-lanes/upstream-omo-audit-20261006` @ `455dee623c9b2f2d2f1e9e68bf7b72a878ee3f0b` |
| Pinned OMO (unchanged) | `/home/indo/code/oh-my-openagent` @ `77f3067f157a4f88e6d8ed48b3a6c338654402ed` |
| Pinned senpi (unchanged) | `fe8c564bf33a2cbbdbbba99c9bd8b45b21e37407` |
| Selection | the 26-name latest set (adds `visualize` and `test-audit`) (`manifest.json.selection` = `targetNames`) |
| Retired | `start-work` |
| Precedence | `packages/omo-senpi/skills` over `packages/shared-skills/skills` |
| Copy mechanism | byte-exact file copy (mode preserved), filtered by `skill-source-filter.mjs` semantics |
| Installed loader | `<install>/skills`, overridable with `MAHO_SKILLS_ROOT` (`OMO_SENPI_SKILLS_ROOT` is a legacy alias) (`manifest.json.loader`) |
| git-bash sibling | native binary name `omo-git-bash`; staged from the single `--git-bash-binary` flag (required by the selected `--skill-source latest` staging) |
| Browser engine runtime | `browser` ships a build-materialized engine runtime (`runtime/browser/omowright/{index.js,page-bundle.js,manifest.json}`) produced by `assets/omo-latest/stage-omowright-runtime.mjs` from `omowright` `github:code-yeongyu/omowright#293ca5002cbd4c8b0c104c5934683385ef7e0d3a`; staged from the single `--omowright-runtime` flag (required by the selected `--skill-source latest` staging). Packaging of upstream skill content only — no desktop/browser implementation, engine authorization or extension bridge. |

`PINS.md` is not modified by this overlay or by either staging mode.

2026-12-10 (omo-removal regression fixes): the shipped skill text names only tools, arguments,
commands and flags mhc provides. Team skills use `team_members` / `team_message` / `team_stop` and
the `team_task_*` board; `oracle` / `plan` / `reviewer` agent types became `category="ultrabrain"` /
`plan-consultant` / `category="unspecified-high"`; ast-grep tools are `mcp_ast_grep_*`; memory
writes go through `memory_apply_patch`; lsp-setup points at mhc's `lsp-client.json` files and
`lsp_diagnostics` (the unusable `scripts/verify-lsp.ts` is removed). `manifest.json.skills` hashes
were refreshed for the edited files.

O06 (v5.1.81 behavior only): `skills/ultrawork/SKILL.md` ships the existing
local MIT default contract with updated metadata. `skills/ultrawork/references/gpt.md`
is a separately authored MIT directive for GPT and DeepSeek V4.1 Flash, not
bytes copied from oh-my-openagent. `manifest.json.skills.ultrawork` binds both
files. This does not advance the overlay-wide pin or its historical `mc:H` inventory.

2026-12-23 (cross-platform fixes): skill scripts and instructions were corrected for Windows, macOS and
non-UTF-8 locales, so the edited files are no longer the upstream bytes. `MIT-SKILLS.md` lists the
changes to skills taken from lazycodex. In `manifest.json`, `source` names the file an entry was
derived from; `bytes` and `sha256` describe the file as shipped.

## License

Every asset in this overlay is MIT. `skills/browser/ATTRIBUTION.md` and the other per-skill
`ATTRIBUTION.md` files carry their own third-party notices; no third-party license text was
stripped or rewritten.

The browser engine runtime is materialized from the pinned `omowright` git dependency and carries
its own `manifest.json` (version, source digest, per-file sha256, immutable commit). It is not
committed (`runtime/.gitignore`), and its third-party terms are the upstream package's; nothing in
this overlay relicenses it.
