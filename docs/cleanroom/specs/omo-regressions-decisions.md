# Owner decisions for the 973103fe7 regression specs (2026-12-10)

These answers close the "Open questions" sections of the specs listed below. Where a spec and
this file disagree, this file wins. Defect ids refer to the regression list (A*, B*, C*, D*, E*).

## General
- Method: MIT clean-room rewrite from the specs. Every defect is restored; nothing is dropped for
  licensing. Externally visible names that skills, configs or scripts use stay verbatim (CLI words,
  tool names, flags, status keys, custom message types, config keys, env names, file paths).
- Security items (session-policy.md, the maho-lsp project-command rule) fail closed.

## ulw-loop-and-continuation.md
- Q1: use `CODEX_GOAL_SNAPSHOT_ERROR` for unparsable input; also accept matching on the old code
  name nowhere (no alias needed). An objective mismatch stays a warning plus acknowledgement.
- Q2: implement the `OMO_ULW_LOOP_STEER: {...}` prompt directive as the skill promises (never drop).
- Q3: yes, `status` warns on an evidence tree mismatch (git is available on the CLI path).
- Q4: confirmed as the spec proposes.
- Q5: a task qualifies as a gate reviewer when its agent/name matches `*-gate-reviewer` OR its
  prompt/task text starts with a gate-review assignment line (`TASK: act as a rigorous final
  verification reviewer` or contains `gate review`, case-insensitive).
- Q6: do not export `OMO_AGENT_TOOLKIT_SURFACE`; keep the default surface.
- Q7: confirmed: the global switch disables only the workflow layer.

## task-integration.md
- Q1: `workflow-update` and `workpool-aggregate` stay on follow-up delivery.
- Q2: on resume, found results trigger a turn immediately.
- Q3: held sessions keep children running and hold their results (no suspend signal).
- Q4: an explicit `model` is respected literally; only category/agent-chosen models get the
  `-fast` sibling.
- Q5: runner/residency keys stay loadable with the "no effect" notice (reported to the owner as a
  known gap: the old in-daemon process runner is not rebuilt in this change).
- Q6: minimal payloads as specified.
- Q7: count team members and workpool workers in `omo-task` as the spec says.

## cli-surface.md
- §5 (`mhc mini`, coordinator/server/session-worker roles): OUT OF SCOPE. They were removed on
  purpose by a later commit (6df14c479), not by the regression. Do not restore them; do not touch
  the dead role variants in this change.
- Q1: `senpi-install` failure exits 1 (the deliberate change stands).
- Q2: no refusal for mhc's own agent directory.
- Q4: the help-dispatch subprocess test lands in the same change as `mhc ulw-loop`.

## claude-code-compat.md
- Q1: nested command files are named `dir/stem` (as the spec says); the plain stem is also accepted
  as an alias when it is unique.
- Q2: when unregistering is not possible, a removed file's command reports "no longer exists" on use
  until `/reload`.
- Q3: accept the §9 default (`importConfigs` missing = `["claude"]`, empty array = off) and record it
  in `docs/divergences.md`.
- Q4: manifest path overrides are not supported in this change (record as a follow-up note in the
  spec).
- Q5: routed commands run in the foreground.
- §10: enable the `claude-plugins` feature of `maho-ext-hooks` in `maho-cli`.

## session-policy.md
- Q1: yes, add the newer effect tools (`browser`, `git_bash`, `session_send`, `team`, `schedule_*`)
  to the effect set.
- Q2: under effect deny, only the read-only memory MCP tools stay.
- Q3: receipt responses keep every key the old build returned (see the spec's §10 table).
- Q4: accept `memory_write=deny` with a mnemopi-only setup (deny the mnemopi write tools).
- Q5: the filesystem guard covers the whole memory root, not just the identity root.

## delegation-defaults.md
- Q1: `fast` lane = `gpt-6-luna` first, then `claude-haiku-5-5`.
- Q2: no Google rung for `visual-engineering`/`writing` in this change.
- Q3: `reviewer` maps to `category: "unspecified-high"` in skill text (no fifth agent).
- Q4: planning agents run in the foreground by default.
- Q5: `librarian` keeps `bash` (read-only research needs `gh`/`curl`).

## profile-config-onboarding.md
- Q1: keep the extra rungs HEAD added, after the restored ones.
- Q3: build Phase B (desktop onboarding RPCs) too.
- Q4: the skill's "bring over your old setup" part points at `mhc import-omo` (restored in
  cli-surface.md); the skill text is updated accordingly in the skills pass.
- Q6: family-prefix match for fallback-architect, as the spec proposes.
- Q9: an untrusted project is a WARN line, not FAIL; `mhc doctor` exits 1 only on FAIL.
- Q10: A17 is the doctor category check (D14), as the spec says.
- Others: as the spec recommends.

## tool-integrations.md
- Q1: add `comment_checker.enabled` (default true).
- Q2: `computer.enabled` keeps the old default.
- Q3: git-master defaults as before, with neutral mhc attribution text.
- Q4: thread tools are local to one machine in this change.
- Q5: gateway rules are filtered by `gateway.scopes` as before.
- Others: as the spec recommends.

## memory-surface.md
- Q1 `auto_identity`: do NOT change the identity existing users get. When the key is unset, behave
  exactly as HEAD does today; honour `path`/`git` only when the user sets the key explicitly.
  Superseded 2026-12-21 by the cross-device memory decision: an unset key means `remote`
  (`memory-engine.md` §2.1); a repository without an origin keeps exactly the identity above, and
  the content of an existing path-keyed store is adopted, never deleted (§2.5).
- Q2: memory checks live at `/memory doctor`; the built-in `/doctor` shows a one-line memory summary.
- Q3: `merge: integration` = keep the run branch for a manual merge, as the spec proposes.
- Q4: dev installs show the ☕ badge.
- Q5: the helper model cost limits as the spec proposes.

## Leak review (2026-12-10)

Reviewer: clean-room spec reviewer (separate session from the writer). This file records owner
answers only; it was checked against the same SUL sources as the specs it answers.

| Checklist item | Result |
| --- | --- |
| No fenced code block from the SUL tree | pass (no fenced code) |
| No translation/paraphrase of SUL comments, doc comments or prompts | pass |
| No SUL constant table mirrored row-for-row unless marked | pass (the model ids `gpt-6-luna` and `claude-haiku-5-5` are catalog interface facts) |
| No SUL test vectors reused as test values | pass (no test values) |
| No proposed identifier is an OmO-internal name | pass |
| OmO-original features | in scope by the owner decision recorded here |

Changes made: none. Note for readers: the memory-surface, profile-config-onboarding and
tool-integrations leak reviews changed several internal tuning numbers that the owner answers
refer to only generically ("as the spec proposes"); the spec files now carry the new values.
