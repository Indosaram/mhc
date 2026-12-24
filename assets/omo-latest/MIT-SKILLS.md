# MIT-licensed skills (relicensed from lazycodex)

These skill directories were replaced with the MIT-licensed copies published in
`code-yeongyu/lazycodex` @ `75b017473c71d669dd9aed0a10e950e70724b283`
(`plugins/omo/skills/<name>`). License text: `LICENSES/lazycodex-MIT.txt`
(Copyright (c) 2026 Yeongyu Kim). `ast-grep` also carries its own `LICENSE`
(upstream `code-yeongyu/ast-grep-skill`, MIT).

| Skill | Changes made in mhc |
| --- | --- |
| coding-agent-sessions | Removed Codex-only `agents/` role files and the "Codex Harness Tool Compatibility" section |
| data-scientist | same |
| debugging | same |
| lsp-setup | same |
| remove-ai-slops | same; restored a top-level heading |
| git-master | same; frontmatter `description` rewritten by mhc |
| ast-grep | same |
| ultrawork | The default is the MIT contract from todo 15 (`crates/maho-ultrawork/contract/core.md`), with on-demand references. `references/gpt.md` is a separately authored, complete MIT directive based on that local contract, not an adaptation of upstream prose. O06 embeds both. |
| ulw-execute | same; Codex harness compatibility table replaced by mhc delegation notes |
| ulw-loop | same; driven through `mhc ulw-loop` (the `--codex-goal-json` flag keeps its historical name) |
| ulw-plan | same; planning delegated to `task` children |
| ulw-research | same; research lanes on `task`/teams |

The `ultrawork` and `ulw-*` rows were added on 2026-10-27 from the same
lazycodex commit; their manifest entries carry the source
`lazycodex@75b01747:plugins/omo/skills/<name>/<path> (MIT)`.

Changed again on 2026-12-23 so that they work on Linux, macOS and Windows:

| Skill | Further changes made in mhc |
| --- | --- |
| ast-grep | installer runs with PowerShell 5.1 or `pwsh`; UTF-8 input and output; note on the Python program name |
| coding-agent-sessions | UTF-8 input and output |
| data-scientist | Git Bash uses the PowerShell uv setup script |
| debugging | cleanup stops the processes recorded in the journal instead of killing by name; PowerShell steps for Windows |
| ulw-research | `scripts/source-commands.mjs` names a program that cannot start |

No content from the SUL-1.0 OmO upstream (`assets/omo-latest` previous bytes,
`oh-my-openagent`) remains in these directories.

## Clean-room skills (2026-10-26)

Written by implementers who were given only a functional spec and the MIT base
(lazycodex @ 75b01747) and never read the SUL-1.0 versions. Each directory has a
`CLEANROOM.md` with inputs and a requirement checklist.

| Skill | Base | Notes |
| --- | --- | --- |
| browser | lazycodex MIT | engine guard rewritten (connected/builtin/none policy, ask-before-irreversible) |
| ultimate-browsing | lazycodex MIT | broadened routing scope |
| frontend | lazycodex MIT / Apache-2.0 parts | capability additions only; base refinements kept |
| init-deep | lazycodex MIT (matrix/templates) | full rewrite; state in `.mhc/init-deep/` |
| refactor, review-work, visual-qa, programming | lazycodex MIT | Codex-only parts removed, base features kept |
| dag-library, visualize, adversarial-plan | none | written from spec only; MIT (c) 2026 Indo Yoon. `adversarial-plan` replaces `hyperplan` |
| give-me-tips (2026-10-27) | none | written from spec only; MIT (c) 2026 Indo Yoon; `tests/static-check.mjs` |
| onboarding (2026-10-27) | none | written from spec only; MIT (c) 2026 Indo Yoon; ships `scripts/savings-estimate.mjs`, `scripts/init-deep-gate.mjs` and `tests/` (replacing `qa-validator.sh` / `qa-savings-fixture.sh`) |

## Ported from openclaw (2026-12-24)

| Skill | Source | Changes made in mhc |
| --- | --- | --- |
| test-audit | `openclaw/openclaw` @ `a05f2cf174d3cfd347633f213d8ec741e6e74ce0`, `.agents/skills/test-audit/` (MIT, Copyright (c) 2026 OpenClaw Foundation; the skill carries its `LICENSE`) | frontmatter `description` rewritten; links to openclaw docs and skills replaced by the `programming` and `review-work` skills; pnpm/Vitest/openclaw gate commands replaced by the repository's own checks |

## Removed

- `mass-ulw` (2026-10-27): dropped from the bundle and listed under `retired` in
  `manifest.json`; graph work goes through the `workflow` tool directly.
- `hyperplan` (2026-10-26): replaced by `adversarial-plan`.

## Still SUL-1.0

Nothing. The last SUL-1.0 portion of this bundle, the `frontend` detect SDK
(`frontend/scripts/detect/**`, `frontend/references/perfection/detect.md`, a byte-for-byte copy
of oh-my-openagent v5.1.52), is removed. No whole skill and no subtree under
`assets/omo-latest/skills` is SUL-1.0, and the removed `crates/omo/**` runtime crates took the
remainder with them. The pool-root developer doc `assets/omo-latest/skills/AGENTS.md`
(`poolDocs`) is a developer doc, not a skill, and is not a licence exception.

## Sync to omo v5.1.52 (2026-10-30)

Skills updated from `code-yeongyu/lazycodex` @ `e809c369053cd5eba7c6008c3dcdde8ac672f505`
(2026-10-28, "sync Codex marketplace v5.1.51"; before the v5.1.52 tag, and its
`plugins/omo/skills/<name>` files are byte-equal to the v5.1.52 contract). Changed
files carry the manifest source `lazycodex@e809c369:plugins/omo/skills/<name>/<path> (MIT)`;
mhc adaptations listed above are kept.

| Skill | lazycodex SHA | Notes |
| --- | --- | --- |
| ast-grep | e809c369 | downloaded `sg` goes to the user cache (`OMO_AST_GREP_BIN_DIR`, else XDG/LOCALAPPDATA `omo-ast-grep/bin`), never the skill dir |
| coding-agent-sessions | e809c369 | finder runs with `python3 -B` and sets `sys.dont_write_bytecode` before importing its package |
| ulw-research | e809c369 | scripts and references byte-equal to lazycodex@e809c369 at the sync (`scripts/source-commands.mjs` changed on 2026-12-23); `SKILL.md` follows the new router + `references/research-collection.md` / `research-delivery.md` split with the mhc tool notes (`task`/`team_create`/`workflow`, `mhc ulw-loop`) re-applied in those references; `AGENTS.md` keeps the mhc single-copy notes |
