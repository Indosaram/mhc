# Profile, config, onboarding, skills and doctor regressions (D1 D2 D3 D4 D8 D9 D10 D11 D12 D14 A17)

Status: behaviour spec for restoring what commit 973103fe7 (removal of `crates/omo/**`) took away
from the default build in these areas. It is the only document the implementer gets for these
items. The spec writer read the pre-removal tree (`/home/projects/mhc-wt/pre-omo-removal`, SUL code,
for understanding only), the current MIT tree (cited below as `HEAD`, paths relative to the
repository root), the shipped skills under `assets/omo-latest/skills` (to learn what they expect
from the runtime), and the regression audits. Everything below is written in the writer's own words.

Repository owner's decision (overrides README rules 3 and 4 for this file): every listed item is
specified even where the feature was OmO-original. Names that users, configs, scripts or shipped
skills depend on are kept verbatim (CLI flags, tool names, custom message types, RPC method names,
file names, config keys, environment variables). Internal identifiers are the implementer's choice
and must be neutral.

| Defect id | Topic | Section |
| --- | --- | --- |
| D1 | Model profile ignores providers declared in `models.json` | [§1](#1-d1--model-profiles-resolve-on-providers-declared-in-modelsjson) |
| D2 | Built-in lane tables, display names and caution line | [§2](#2-d2--built-in-lane-tables-display-names-caution) |
| D3 | `[model-profile]` / `[config-hot-reload]` outcome lines on stderr | [§3](#3-d3--outcome-lines-must-not-go-to-stderr) |
| D4 | Onboarding tour: `--onboard`, three tools, first-launch messages, `omo.onboarding.*` RPCs | [§4](#4-d4--in-chat-onboarding-tour) |
| D8 | fallback-architect (directive and notice after a refusal-driven fallback) | [§5](#5-d8--fallback-architect) |
| D9 | init-deep advisor session-start select; `/init-deep` runs the shipped skill | [§6](#6-d9--init-deep-advisor-select-and-init-deep) |
| D10 | Bare `/<skill>` autocomplete | [§7](#7-d10--bare-skill-autocomplete) |
| D11 | `OMO_SENPI_SKILLS_ROOT` documented but ignored | [§8](#8-d11--omo_senpi_skills_root) |
| D12 | oh-my-openagent / oh-my-opencode config merge and startup notices | [§9](#9-d12--legacy-openagent-config-merge-and-startup-notices) |
| D14 | `mhc doctor` checks: config load, project trust, credentials storage, task categories, ast-grep, package integrity | [§10](#10-d14-and-a17--mhc-doctor-checks) |
| A17 | `mhc doctor` task-category check (the defect list marks it "=D8"; the matching item is D14) | [§10.4](#104-task-category-coverage-a17) |

Shared rules for every section:

- Tests follow the repository rule: no fixed sleeps or polling; await the exact event with a bounded
  timeout; temp directories for every file the test touches; a test that needs an external program
  fails (not skips) when it is missing unless the section says otherwise.
- "Log" in this spec means a record in the session log written by `maho_core::session_log::SessionLogger`
  (HEAD `crates/maho-core/src/session_log.rs:156-183`, file `<agent dir>/logs/session.log`, content-free:
  only the allow-listed data keys are kept). It never means stderr.
- New extensions are registered in `mit_config_factories()` (HEAD
  `crates/maho-cli/src/cli/default_extensions.rs:112-165`).
- Every user-visible sentence is the implementer's own unless this spec marks a string as an
  interface fact.

---

## 1. D1 — model profiles resolve on providers declared in `models.json`

### 1.1 Symptom today

A user whose only working provider is one they declared themselves in `<agent dir>/models.json`
(for example a gateway provider that lists `claude-opus-5-5`) gets "no model of profile
daily-normal is available" at every non-TUI session start, and the session keeps its previous model.
HEAD's built-in rungs only try the providers ranked for each model
(`crates/maho-model-select/src/profile.rs:58-71` `recommended_rung`, `:363-397` `match_rung`), and
nothing reads the providers the user declared.

### 1.2 Behaviour to restore

**Declared providers.** Read `<agent dir>/models.json` (JSONC: comments and trailing commas
allowed). Take the top-level `providers` object. For each provider key, in the order it appears in
the file, collect the `id` string of every element of its `models` array, in array order, ignoring
elements without a non-empty string `id`. A provider that declares no model ids (an entry that only
overrides `baseUrl`, headers or credentials of a built-in provider) is not a declared provider.
A missing file, an unreadable file, a parse error or a `providers` value that is not an object all
mean "no declared providers"; none of these produce a notice or an error.

**Where the fallback applies.** Only to rungs of a **built-in** profile (a profile not replaced by
the user in `model_profiles`). It never applies to:
- rungs of a user-defined profile (they keep HEAD's exact matching, `profile.rs:369-379`);
- a `model_profile` pin (`provider/model`);
- bare-model user rungs (they already match on any provider).

**Matching order.** For one rung: first HEAD's existing walk over the rung's listed providers. Only
if that finds nothing, walk the declared providers in declaration order and take the first one that
- is not already one of the rung's listed providers,
- declares exactly the rung's model id (plain string equality with the id as the rung spells it), and
- is listed in the candidate pool as exactly `<provider>/<that id>` (the pool is HEAD's
  `available` minus the request-auth probe exclusions, `profile.rs:399-465`).

No fuzzy matching and no provider id transform happen on this fallback: a declaration is the
permission, so a provider's own wider catalog never lends an undeclared id to a built-in lane.
Rungs are still tried in order; a later rung served by a listed provider never beats an earlier rung
served through a declared provider. The resolved reasoning is the rung's reasoning. The skipped
labels and the unavailable chain labels are unchanged (they still show the rung's first listed
provider).

A candidate found through a declared provider goes through the request-auth probe exactly like any
other non-pin candidate (model-selection.md §6.6); if it is excluded, resolution continues.

### 1.3 Where

- `crates/maho-model-select/src/profile.rs`: `match_rung` (`:363`), `resolve_profile` (`:399`) and
  `resolve_default` (`:467`) take the declared-provider list as an extra input (an ordered list of
  `(provider, ids)`); the fallback runs only when the profile is not user-defined.
- `crates/maho-model-select/src/probe.rs:300` already parses `models.json` for the rotation flag;
  put one shared reader next to it so the file is parsed with the same JSONC rules. Re-reading the
  file on each session start is acceptable; an optional cache keyed on modification time and size
  may be added.
- `crates/maho-model-select/src/ext.rs:486-516`: read the declared providers from `ctx.agent_dir`
  and pass them to both resolve calls.
- `crates/maho-doctor/src/lib.rs:99-107`: pass the same list (agent dir from
  `maho_core::config::get_agent_dir()`), so `mhc doctor` reports the same result the session gets.

### 1.4 Tests (given / when / then)

1. Given `models.json` declaring provider `gw` with models `[{id: "claude-opus-5-5"}]`, and the
   available list `["gw/claude-opus-5-5"]`, when `daily-normal` is resolved, then the result is
   resolved to `gw/claude-opus-5-5` with the rung's reasoning and no skipped rungs.
2. Given `gw` declares only `glm-5.3` and the available list is `["gw/claude-opus-5-5"]`, when
   `daily-normal` is resolved, then the first rung is not served by `gw`.
3. Given `anthropic/claude-opus-5-5` and `gw/claude-opus-5-5` both available and `gw` declaring
   the id, when `daily-normal` is resolved, then `anthropic` wins (listed providers first).
4. Given providers `a` and `b` both declaring the id, `a` first in the file, both available, then
   `a` is chosen.
5. Given a `models.json` provider entry with only `baseUrl` (no `models`), then it is not a
   declared provider.
6. Given `models.json` that does not parse, when resolving, then no error, and the result equals the
   result without the file.
7. Given a user-defined profile `p` with rung `anthropic/claude-opus-5-5` and only
   `gw/claude-opus-5-5` available with `gw` declaring it, then `p` is unavailable.
8. Given `model_profile` = `anthropic/claude-opus-5-5` (pin) in the same setup, then unavailable.
9. Given rung 1 served only via declared `gw` and rung 2 served by a listed provider, then rung 1
   wins.
10. Given the declared candidate excluded by the probe (exclusion set contains
    `gw/claude-opus-5-5`), then resolution moves on to the next rung.
11. Given a fully declared gateway `gw` declaring `claude-opus-5-5` and a doctor run with that
    `models.json` and `auth.json` credential, then `mhc doctor` prints a PASS line naming
    `gw/claude-opus-5-5`.

### 1.5 Real-surface check

On a machine whose only working provider is a declared gateway serving `claude-opus-5-5`:
`mhc doctor` shows `PASS daily-normal resolves to <gateway>/claude-opus-5-5 (medium)`, and
`mhc -p "say ok"` starts on that model (visible in the `model-profile:applied` session entry of the
saved session file) instead of reporting that no model of the profile is available.

---

## 2. D2 — built-in lane tables, display names, caution

### 2.1 Symptom today

HEAD builds the four lanes from a reduced list (`profile.rs:186-242`): `geeky-normal` has only
`gpt-6.1-sol` and `gpt-6-astra`, `gpt-6.2-astra` and the Sol tiers are gone, `daily-normal` swapped
`claude-fable-5-2` for `glm-5.3`, labels read "Daily (normal)" (`profile.rs:73-84`), and no lane
carries a caution. Users with only GPT-6.2 or Sol-fast access resolve no geeky lane.

### 2.2 Lane table to restore (owner-confirmed product data)

The table below is the behaviour users had before the removal and is reproduced because it is the
regression being fixed (it decides which model a user's session starts on). It is marked an
**interface fact / owner-approved product data**: lane ids and display names are user-visible names,
and the rung list is the model choice users' existing `model_profile` settings resolve against
(owner decision Q1 keeps it and appends HEAD's extra rungs). Provider groups:

- **Claude group**: `anthropic-subscription`, `anthropic`, `anthropic-api`, `github-copilot`,
  `opencode` (equal to HEAD `maho-ext-recommended-models` `CLAUDE_PROVIDERS`).
- **Kimi group**: `kimi-coding`, `kimi-for-coding`, `moonshotai`, `opencode-go` (HEAD
  `KIMI_PROVIDERS`).
- **GPT group**: `chatgpt-subscription`, `openai`, `github-copilot`, `opencode` (HEAD `GPT_PROVIDERS`).
- **GPT-6.2 Astra group**: `chatgpt-subscription`, `openai`, `opencode` (Copilot does not serve 6.2).
- **Sol group**: `chatgpt-subscription`, `openai`.

| Lane id (interface) | Display name | Family / tier | Caution | Rungs in order: providers → model @ reasoning |
| --- | --- | --- | --- | --- |
| `daily-normal` | `Daily · Normal` | daily / normal | none | Claude → `claude-opus-5-5` @ medium; Claude → `claude-fable-5-2` @ medium; Kimi → `kimi-k3.1-pro` @ max |
| `daily-heavy` | `Daily · Heavy` | daily / heavy | none | Claude → `claude-fable-5-2` @ high; Claude → `claude-fable-5-1` @ xhigh |
| `geeky-normal` | `Obsessive · Normal` | geeky / normal | yes | 6.2 Astra → `gpt-6.2-astra` @ medium; GPT → `gpt-6-astra` @ medium; Sol → `gpt-6.2-sol-fast` @ medium; Sol → `gpt-6.2-sol` @ medium; Sol → `gpt-6.1-sol-fast` @ medium; Sol → `gpt-6.1-sol` @ medium; GPT → `gpt-5.6-sol` @ medium |
| `geeky-heavy` | `Obsessive · Heavy` | geeky / heavy | yes | 6.2 Astra → `gpt-6.2-astra` @ high; GPT → `gpt-6-astra` @ high |

Lane ids, order (`daily-normal`, `daily-heavy`, `geeky-normal`, `geeky-heavy`) and family/tier stay as
in HEAD. The middle dot in the display names is U+00B7.

**Launch gate (keep HEAD's mechanism).** HEAD stages a launch-gated `claude-fable-5-5` rung
(`profile.rs:86-145`, `gate_rungs`) which is removed while the release flag in
`maho-ext-recommended-models` is off. Keep the mechanism and place that gated rung (at `xhigh`)
first in `daily-heavy`; with the flag off, as today, the lane is exactly the table row above.
HEAD's `same_family_top_model` rung and the extra rungs HEAD added (`glm-5.3` in `daily-normal`,
`claude-opus-5-5` @ high in `daily-heavy`, `gpt-6.1-sol` @ high in `geeky-heavy`) are not part of the
restored lanes (open question Q1).

**Caution.** Both Obsessive lanes carry a one-line caution. Required facts: the lane is not
recommended for writing or for everyday work (it is meant for one hard task). The wording is the
implementer's; it must be one line and is meant to be shown emphasised (bold in Markdown-capable
renderers).

**Rung providers are explicit.** Because several rungs use a provider list that differs from the
model's entry in `maho_ext_recommended_models::ranked_providers` (for example `gpt-6.1-sol` is
served only by the Sol group in this lane), each built-in rung carries its provider list directly
instead of deriving it from `ranked_providers`. Default reasoning levels come from the table, not
from `RECOMMENDED_DEFAULT_MODELS`. `ranked_providers` may additionally learn `gpt-6.2-astra`,
`gpt-6.2-sol`, `gpt-6.2-sol-fast`, `gpt-6.1-sol-fast`, `gpt-5.6-sol` with the groups above; that is
optional and must not change the recommended-models default list.

### 2.3 User overlay: new `caution` key

`model_profiles.<id>.caution` (string, optional) becomes an accepted key (add it to
`crates/maho-config/src/schema.rs` beside `display_name` at `:218`, to
`docs/cleanroom/specs/config-keys.md` §`model_profiles`, and regenerate the published schema). Merge
rule identical to `display_name` (HEAD `merge_profiles`, `profile.rs:275-330`): a user entry's
value wins; when the user entry replaces a built-in and has no `caution`, the built-in's caution is
inherited; a new user profile without the key has none.

### 2.4 Where the labels and caution show

- The model-profile outcome text (`crates/maho-model-select/src/ext.rs:243-337` `notice_for`):
  the profile label is `id (Display name)` whenever the display name differs from the id (HEAD rule,
  `:249-254`), and the applied text ends with the caution, emphasised, when the resolved profile has
  one. The `model-profile:applied` details gain `"caution": <string|null>`.
- `mhc doctor` "Model profile" section (`crates/maho-doctor/src/lib.rs:85-138`): the `active` line
  shows `id (Display name)`; for the default walk it names the lane that resolved; a line
  `caution <text>` follows when the resolved lane has one.

### 2.5 Tests

1. Given no user config, when the built-in profiles are listed, then ids, display names,
   family/tier, cautions (only the two Obsessive lanes) and every rung label/reasoning equal the
   table.
2. Given the release flag off, then `daily-heavy` starts with `claude-fable-5-2` @ high; given the
   flag on (test-only parameter of `build_builtin_profiles`), then the gated rung comes first at
   `xhigh`.
3. Given available `["openai/gpt-6.2-astra"]`, when `geeky-normal` resolves, then
   `openai/gpt-6.2-astra` @ medium.
4. Given available `["github-copilot/gpt-6-astra", "github-copilot/gpt-6.2-astra"]`, then
   `geeky-normal` resolves to `github-copilot/gpt-6-astra` (6.2 is not taken from Copilot).
5. Given available `["openai/gpt-6.2-sol-fast"]` only, then `geeky-normal` resolves to it; given
   `["openai/gpt-6.2-sol"]` only, then it resolves to `gpt-6.2-sol` (not unavailable, not the fast id).
6. Given available `["anthropic/claude-fable-5-2"]` only, then `daily-normal` resolves to it @ medium
   with `anthropic-subscription/claude-opus-5-5` in skipped.
7. Given `model_profiles.geeky-normal = {models: ["openai/gpt-6-astra"]}`, then the merged lane keeps
   display name `Obsessive · Normal` and the built-in caution; given it also sets
   `caution: "Use for one focused task only."`, then that text replaces it.
8. Given `model_profile: geeky-normal` resolving, then the applied text contains
   `geeky-normal (Obsessive · Normal)` and the caution; given `daily-normal`, then no caution.
9. Schema: `model_profiles.x.caution` of type string is accepted; a number is an invalid value.

### 2.6 Real-surface check

`mhc doctor` with `model_profile: geeky-normal` in `~/.omo/omo.jsonc` and an `openai` key: the
Model profile section shows `active  geeky-normal (Obsessive · Normal)`, a PASS line resolving to
`openai/gpt-6.2-astra (medium)` (when the catalog lists it), and the caution line.

---

## 3. D3 — outcome lines must not go to stderr

### 3.1 Symptom today

`crates/maho-model-select/src/ext.rs:422-425` and `crates/maho-config/src/ext/hot_reload.rs:273-276`
write every outcome, skip and failure with `maho_ext_api::diagnostic`, which is the process stderr
outside the TUI. Every print / json / rpc session (including delegated children and memory workers)
prints `[model-profile] …` lines on stderr; scripts that read stderr see noise. Note: the
pre-removal build also routed these through a stderr-backed logger (prefixed `maho-omo warn:`), so
this is the intended behaviour, not a byte-for-byte restoration.

### 3.2 Behaviour

- Neither extension writes to stderr or stdout, in any mode, for any outcome, skip, retirement note,
  probe failure, rejection, reload or stand-down.
- Each such event is recorded in the session log (`SessionLogger::create(Some(agent_dir), …)`):
  - model profile: event `model_profile`, data keys from the allow-list only — `action` (`applied`,
    `unavailable`, `empty`, `unknown`, `registry_missing`, `retired`, `skipped_candidate`,
    `kept_candidate`, `set_model_failed`, `set_thinking_failed`, `entry_failed`), `provider`,
    `model`, `reason`, `count` (number of skipped rungs or auth failures);
  - hot reload: event `config_hot_reload`, `action` (`rejected`, `reloaded`, `gave_up`,
    `stood_down`, `unwatched`), `count` (number of paths). Paths and error texts are not logged
    (content-free log); the host extension already shows the reload / rejection to a UI user
    (`crates/builtins/maho-ext-config-reload/src/lifecycle.rs:137,170`).
  - Model-profile warning lines from the launch gate (`profile.rs:175-184`, which use
    `maho_support::log`) follow the same rule.
- Everything else stays: the `model-profile:*` session entries, the UI notifications when the
  session has a UI (`ext.rs:228-240`), and the host's own hot-reload notifications.
- `maho_support::log` has no sink installed in HEAD (grep `set_log_sink`: only tests); keeping or
  removing those calls is the implementer's choice, but they must not be relied on as the log.

### 3.3 Where

`crates/maho-model-select/src/ext.rs` (`log_line`, the `OutcomeHost::log` impl and all callers at
`:499,519,523,554,564`); `crates/maho-config/src/ext/hot_reload.rs` (`log_line` and callers at
`:364,376,409,470,482`). `maho-model-select` reaches `maho-core` through `maho-config` already; add
the direct dependency if needed (no cycle: `maho-core` does not depend on either crate).

### 3.4 Tests

1. Given a capturing stderr writer installed with `maho_tui::process_stdio::set_stderr_writer`, a
   json-mode session start whose `model_profile` is unknown, when the model-profile handler runs,
   then nothing was written to the captured stderr, and `<temp agent dir>/logs/session.log` holds
   one `model_profile` record with `action: unknown`.
2. Same for a resolved profile (`action: applied`, `provider`, `model` set) and for an unavailable
   profile with one probe failure (`skipped_candidate` record plus `unavailable`).
3. Given the hot-reload extension registered with a missing `~/.omo`, then the "cannot be watched"
   event is a `config_hot_reload` record with `action: unwatched` and stderr stays empty; given a
   published `config-watch:rejected` payload with two paths, then an `action: rejected, count: 2`
   record.

### 3.5 Real-surface check

`mhc -p "say ok" 2>err.txt` with an unresolvable `model_profile` set: `err.txt` contains no
`[model-profile]` and no `[config-hot-reload]` line; `~/.omo/agent/logs/session.log` contains the
`model_profile` record.

---

## 4. D4 — in-chat onboarding tour

### 4.1 What the shipped skill expects

`assets/omo-latest/skills/onboarding/SKILL.md` drives a first conversation and depends on these
runtime pieces, all absent in HEAD (no match for any of the names below in `crates/`):

- CLI flag `--onboard` (forces a re-run of the tour);
- three tools in the search group `onboarding`: `onboarding_session_history`,
  `onboarding_understand`, `onboarding_memory_apply`;
- hidden custom messages `omo-onboarding:bootstrap`, `omo-onboarding:context`,
  `omo-onboarding:history`;
- a welcome widget keyed `omo-onboarding`, and the kill-switch flag
  `omo-senpi-onboarding-disabled`;
- completion is marked by the runtime when the tour turn finishes;
- optionally the host RPC `omo.onboarding.apply`, a scan block and a migration inventory.

HEAD's `crates/maho-onboarding` is the provider/key wizard (`mhc setup`, first-run gate in
`crates/maho-cli/src/cli/first_run.rs:236`); it stays as is and runs before any session when no model
is usable. The tour is a separate, in-session feature that needs a working model.

### 4.2 Scope and phasing (recommendation)

- **Phase A (implement now):** flag, eligibility, welcome widget, first-launch context message,
  forced bootstrap, background history message, completion tracking, the three tools, and the
  `omo.onboarding.state.*` RPCs. Without a scan block or migration inventory (the skill already
  handles their absence: "there may be no scan block").
- **Phase B (only if a client still calls them, Q3):** the desktop RPCs `omo.onboarding.scan`,
  `.apply`, `.understand`, `.projects`, `.sessions` (§4.11), plus the scan block / migration inventory
  in the context messages (§4.6.3, Q4).

### 4.3 State directory and files (on-disk interface facts)

State directory: `<agent dir>/omo-senpi/omo-native/` (existing installs already have files there;
`docs/cleanroom/specs/agent-home.md` §4 treats `onboarding-completed` there as a legacy setup marker,
which stays consistent with this section).

- `onboarding-completed` — the **claim** marker (name kept for compatibility). Created exclusively,
  mode 0600 on Unix. Content: one JSON object with `claimedAt` (ISO-8601 time), `version` (2),
  `owner` `{pid, processStart}` (`processStart` is the owner's process start identity, or null when
  unknown) and a random `nonce`. A file whose content does not parse, or that has no string
  `claimedAt`, is an older-format marker and **means completed**; it is never taken over.
- `onboarding-completion` — the **completion** record. Created exclusively (an existing one is kept;
  the first completion time wins), mode 0600. Content: `{completedAt, version: 2}`.

Rules:
- *Completed* = a completion record exists, or the claim marker is an older-format marker. Its time
  is `completedAt` when valid, else the file's modification time.
- *Claim*: fails when completed. Otherwise create the claim marker exclusively. If it exists, read
  it: a holder that is alive keeps it (claim fails). A holder is gone when its pid is not running,
  or the pid runs with a start identity that provably differs from the recorded one (pid reuse);
  anything unprovable counts as alive. A claim without an owner is stale after 12 hours. A gone or
  stale holder is taken over so that exactly one of several concurrent claimants wins (for example:
  exclusively create a lock file whose name derives from a hash of the observed marker bytes, re-read
  the marker, replace it atomically only if unchanged and still not completed, then remove the lock).
  Reuse an existing pid-liveness / start-identity helper (for example
  `crates/maho-isolation/src/owner.rs:28` `process_start_token`, `crates/maho-config/src/migrate/mod.rs:121`
  `process_alive`) rather than adding a third copy.
- *In progress* = not completed and the claim marker is held by a live owner.
- *Release* = remove the claim marker (a completion record stays).
- *Reset* = remove the completion record and the claim marker.
- "Show the welcome" uses the simple test "claim marker or completion record exists → do not show".

### 4.4 Flags and eligibility

- `--onboard` (boolean, default false). Description in the implementer's words ("start the guided
  tour"). The flag is consumed once per process: after the first forced start, later sessions in the
  same process behave as unforced.
- `--omo-senpi-onboarding-disabled` (boolean, default false): turns the whole tour off (tools stay
  registered; nothing is injected or claimed).
- Eligible = the session has a UI, the session kind is interactive, and the disable flag is off.

### 4.5 Session start (reason `startup`, TUI mode, eligible)

- Not forced: if neither claim marker nor completion exists, set the widget `omo-onboarding` to one
  line that welcomes the user by the product command name (`mhc`) and invites them to ask anything.
  Nothing else.
- Forced (`--onboard`): if this process already has a pending tour run, do nothing. Otherwise claim;
  a forced start proceeds even when the claim fails (it just does not own the marker). Mark the flag
  consumed, clear the `omo-onboarding` widget, and send a hidden custom message
  `omo-onboarding:bootstrap` (display false) that triggers a turn and is delivered as a follow-up. Its
  content tells the model to follow `<skills root>/onboarding/SKILL.md` and to speak first with a
  greeting (the skill identifies this case by the custom type; wording otherwise free).
  If sending fails: release the claim if this process owns it, clear the pending run, show the
  welcome again when not completed, and return the error.

`<skills root>` is the bundled root resolved by `maho_skills` (HEAD
`crates/maho-skills/src/root.rs:163-189`; use `bundled_skills_root()` or the `SkillsExtension`
resolver so the same override rules apply).

### 4.6 Before agent start (first real prompt)

Handle only `before_agent_start` events whose `trigger` is `"prompt"` (not extension- or
delivery-triggered turns). The handler must be marked preview-safe
(`ExtensionHandlerOptions.preview_safe`, HEAD `crates/maho-ext-api/src/types.rs:3061`).

1. Not eligible → nothing.
2. *Forced* = `--onboard` set and not yet consumed in this process.
3. Preview (`event.preview` true): never claim, never start the history scan. Return the same
   message the real event would return, but only if no run is pending, no claim is in flight, and
   either forced or claimable (not completed and not in progress). Otherwise nothing.
4. Real event: claim; if the claim fails and not forced → nothing. If forced, mark it consumed. In
   TUI mode clear the welcome widget. The history scan does not start here (§4.7).
5. If the current branch already contains an `omo-onboarding:context` custom message → nothing (one
   context per conversation branch).
6. Return a hidden custom message `omo-onboarding:context` (display false) as the
   before-agent-start addition.

#### 4.6.1 Context message content (interface facts)

The shipped skill recognises the two cases by how the content starts, so these openings are
interface facts:
- forced re-run: content starts with `Follow <skills root>/onboarding/SKILL.md. Tour using their message.`
- first launch: content starts with `Answer fully;` and then, in the implementer's words: answer the
  user's actual request completely, greet in their language, offer the tour in one line, and only on
  acceptance follow `<skills root>/onboarding/SKILL.md`.

#### 4.6.2 Pending run and completion

The claimed run is remembered for the session id that claimed it. Then:
- `agent_start` → the run becomes active.
- `agent_end` while active → remember the outcome; if the turn will not be retried and it ended
  without a usable reply (no assistant message, last assistant stop reason `error` or `aborted`,
  stop details of type refusal/sensitive, the run was aborted, or the final tool result is an abort
  error), release.
- `agent_settled` while active → if the remembered outcome is unusable, release; otherwise write the
  completion record (a write failure is logged, not raised — the held claim still prevents a re-run)
  and mark this process's tour as finished (no further claims in this process).
- `input_disposition` rejected before the run became active → release.
- `session_abort` or `session_shutdown` → release.
- Release = remove the claim marker if this process owns it (a removal error is returned), forget the
  pending run, and, if eligible in TUI and not completed, show the welcome again.
Events for another session id are ignored.

#### 4.6.3 Scan block and migration inventory (Phase B only)

When a scan exists, the content may continue with a migration inventory sentence starting
` Migration inventory (from the same scan omo setup runs): ` and, after a blank line, a scan block
whose first line starts `Onboarding scan <scanId> ` and whose last line starts `Value summary: `
(both prefixes are quoted by the skill). Rows list found items by id, kind and state, never secret
values. HEAD has no importer behind `omo setup`; do not emit either part until one exists (Q4).

### 4.7 Background history message

Started once per claimed run, and only after the person accepted the tour and consented: the first
`onboarding_understand` call with `consent: true` from the session that holds the claim (owner
decision, 2026-12-11 review: transcript excerpts must not reach the provider before consent). Runs off the event loop with a hard budget
(suggested 8 s; at the budget every pending read stops and nothing more is read). It reads the newest
sessions (suggested ≤ 10, from the last 21 days) from the history sources of §4.8 and builds one
line: that it comes from a background scan, how many sessions, a pointer to
`onboarding_session_history` for more, then per session: date, source, working directory, the first
request (or title) clipped to roughly 140 characters, and an arrow plus the clipped outcome when
known. If the scan produced something and a run is still pending, send it as hidden custom message
`omo-onboarding:history` (display false) with `trigger_turn: false`, delivered on the next turn
(`DeliverAs::NextTurn`). A failure or empty result sends nothing and allows a later consent to retry.

### 4.8 Session-history scanner (shared)

Sources:
- Claude Code: home `CLAUDE_CONFIG_DIR` (trimmed, `~` expanded) else `~/.claude`; transcripts under
  `projects/` (JSONL).
- Codex: home `CODEX_HOME` else `~/.codex`; transcripts under `sessions/` (JSONL).
- mhc's own session files (`<agent dir>/sessions`, session format v3) contribute **projects**
  (directories where a real session ran; a session that only started and did nothing does not count).

Per transcript, a **digest**: a stable session key, source (`claudeAgent` or `codex` — source names
are interface facts of the RPC wire, §4.11), provider session id, working directory, title, model,
start and last-activity times, message count, the first user request, tools used with counts, files
changed, a short outcome (last assistant text), and a truncated flag. Never secrets: run the
existing secret redaction (`crates/maho-memory/src/redact.rs`) over all text fields. Bounds (suggested,
implementer may tune): read at most the first 16 KiB for metadata and 2 MiB per transcript for the
digest, digest JSON ≤ 6 KiB, at most 4 000 transcripts per source, default window 45 days.
Directories under the system temp dir, under mhc-managed worktrees, and the home directory itself
are not projects.

Digests of one scan are written to `<state dir>/onboarding/scans/<scanId>/digests.jsonl`, one JSON
object per line (the tool output names this file; field names are the implementer's).

### 4.9 Tools (interface facts: names, parameters, group)

All three: exposure "search" with search group `onboarding` and lazy activation (HEAD
`ToolDefinition.search_group` / `allow_lazy_activation`, `types.rs:4093-4094`), sequential
execution, parameters schema with `additionalProperties: false`. Registered in every mode (the
disable flag does not remove them).

#### `onboarding_session_history`

Parameters: `workspace_root` (string, min length 1, optional), `recent_days` (integer 1–365,
optional). Unknown properties, an empty root, or days outside the range are rejected.
Behaviour: read-only, no network, no model. Runs the scanner with a fresh scan id (`tui-<uuid>`),
optionally restricted to projects at or below `workspace_root` and to the given window. Output text,
in this order: the scan id; one line per source (`projects`, `sessions`) with found / read / cap
counts or the failure reason; the projects newest first (path, sources, thread count, last active
time; at most 30, then a "N more" line); then the digests header naming the count and the
`digests.jsonl` path, followed by at most 30 digests as single JSON lines and a line saying how many
more are in the file. Details: scan id, digests file path, per-source counts or error, project
count, digest count.

#### `onboarding_understand`

Parameters: `consent` (boolean), `model` (string, min length 3, optional; `provider/model`).
- `consent` not `true` → error result (no details) telling the model to ask the user first because
  digests go to the model provider; nothing is read or sent. This check runs before anything else.
- Model = the `model` parameter, else the session's current model; none → error asking for
  `provider/model`.
- Runs the session-history scan once per process (only a success is kept; a failed or panicking scan
  is retried on the next call). No scan → error saying to continue with what is visible.
- Understanding pass: group digests by project; one model step per project that has at least two
  sessions, plus one step for the single-session projects together. Each step gives the model the
  digests (and the project's root `AGENTS.md` when present) and asks it to propose durable facts
  about the user or the project; every fact must cite at least two session keys it read. Bounds
  (suggested): at most 10 candidates in total, 120 s for the run, 20 s per step, 256 KiB of input
  read, each failed step retried once; if the model fails twice the run ends in the scan-only
  fallback. The tool call's abort signal stops the run, which ends with the candidates found so far.
  Use the existing model plumbing of the memory facts lane (`crates/maho-memory/src/facts_lane.rs:47`
  `TextModel`, `crates/maho-memory/src/engine_session.rs:85` registry-backed model) and its fact
  record type (`crates/maho-memory/src/facts_extraction.rs`); the prompt is new and carries only these
  facts.
- Candidates are kept in memory under a new understanding id; nothing is persisted.
- Output text (quoted by the skill, so the shape is an interface fact): first line
  `understanding <understandId>`; one `step: <label>` line per finished step; then either a line
  `N candidate fact(s) (nothing is saved yet):` (singular "fact" for one) followed by one line per
  candidate `- [<candidateId>] (<about NAME | project>, from <n> sessions) <text>`, or — in the
  fallback — one line saying the model could not read the sessions and to continue from the scan
  only. Details: `understandId`, `candidates`, and `fallback: "scan_only"` in the fallback case.

#### `onboarding_memory_apply`

Parameters: `understand_id` (non-empty string, required), `selected` (array of non-empty strings,
required).
- Unknown or already-closed understanding id → error ("no open understanding…"), nothing written.
- Any selected id that is not a candidate of that understanding → error naming them, nothing written.
- Empty selection → success, text saying nothing was selected, details `{outcome: "no_facts",
  affectedPaths: []}`.
- Memory not available in this session (memory extension off or no store) → error saying memory is
  off and nothing was written.
- Otherwise write exactly the selected candidates in **one** memory commit through the facts-lane
  writer (expose a crate-level entry around `crates/maho-memory/src/facts_lane.rs:393`
  `apply_records`, taking the writer lock itself, with provenance naming the onboarding session).
  Results:
  - committed → text naming the count, the commit sha shortened to 10 characters and the affected
    paths; details `{outcome: "committed", sha, affectedPaths}`; the understanding id is closed;
  - another terminal outcome → text `Not written (<outcome>).` (the skill quotes `Not written (`);
    details `{outcome, affectedPaths}`;
  - failure → error text `Not written: <reason>`; details `{kind: "unavailable", reason}`.

### 4.10 State RPCs (Phase A)

Registered with `ExtensionApi::rpc_handle` (HEAD `types.rs:6334`). Request payload ignored. Each
answers `{completed: bool, completedAt: string|null, inProgress: bool}` (interface facts), computed
after the action:
- `omo.onboarding.state.get` — no action.
- `omo.onboarding.state.complete` — write the completion record (error if the write fails).
- `omo.onboarding.state.reset` — reset (both files) and forget this process's pending run so the next
  prompt can onboard again.

### 4.11 Desktop RPCs (Phase B, interface facts only)

If implemented, keep these method/event names and wire keys:
- `omo.onboarding.scan` (request `{includeCustomProviders?: bool}`; answers `{scanId}` or
  `{kind: "unavailable", reason}`), events `omo.onboarding.scan.event` with
  `{scanId, kind (source_started|item|source_done|source_failed|done), source (detect|providers|credentials|assets|model-choices|projects|sessions|all), item? {id, kind, state, detail?, project?}, counts? {found, read, cap|null}, elapsedMs, reason?}`.
- `omo.onboarding.apply` (request `{scanId, stages: [credentials|assets|providers|model-choices]}`;
  answers `{scanId, applied, notices?}`, `{kind: "unavailable", reason}`,
  `{kind: "stale", reason, paths, applied?}` or `{kind: "invalid", reason}`).
- `omo.onboarding.understand` (request `{scanId, model, consent: true}`; answers `{understandId}` or
  unavailable/invalid), events `omo.onboarding.understand.event` with
  `{understandId, scanId, kind (step_started|step_done|step_failed|fact|budget|done), step? {id, label, project?, sessions}, fact?, budget? (tool_calls|read_bytes|total_ms|step_ms|max_facts), bytesRead, toolCalls, elapsedMs, reason?, retrying?, skipped?, candidates?, fallback? ("scan_only"), stopped?}`;
  `omo.onboarding.understand.skip` (`{understandId, project}`) and
  `omo.onboarding.understand.stop` (`{understandId}`).
- `omo.onboarding.projects` (request `{homes: [{source: claudeAgent|codex, homePath}], importedProjects: [{id, workspaceRoot}], excludedDirectories: [string], managedWorktreeDirectories: [string]}`)
  answers the project scan; `omo.onboarding.sessions` (request `{workspaceRoot, homes, completed: [transcript identity], excludedDirectories, managedWorktreeDirectories}`) answers `{scanId}` then
  pushes `omo.onboarding.sessions.event` frames `{scanId, kind: "outcome", outcome: {_tag: Importable|AlreadyImported|Duplicate|Skipped, …}}` and finally `{scanId, kind: "done"}`. Malformed requests answer `{kind: "unavailable", reason}`.
Events are emitted on the existing extension-RPC event channel used by other extensions.

### 4.12 Where

- `crates/maho-onboarding`: add the tour module (state files, claim, eligibility, message
  building, scanner, tool definitions and RPC handlers). Keep the existing wizard modules untouched.
  The crate must not depend on `maho-memory`; it declares a small trait for "apply these fact
  records in one commit" and "run this text model", implemented in `maho-cli`.
- `crates/maho-cli/src/cli/`: a glue module (next to `first_run.rs`) that builds the extension with
  the memory-backed implementations and registers `factory("onboarding", …)` in
  `mit_config_factories()`.
- Flags reach the CLI through the extension flag registry (as other extensions' flags do), so
  `mhc --onboard` parses.
- `crates/maho-cli/src/cli/help.txt`: list `--onboard`.

### 4.13 Tests

1. Claim on an empty state dir creates `onboarding-completed` with `claimedAt`, `version: 2`, owner
   pid; a second claim by another live pid fails; state reads in progress.
2. A claim by a dead pid (injected liveness) is taken over and leaves exactly one file besides the
   lock-free state; a reused pid with a different start identity is taken over.
3. An ownerless claim younger than 12 h is in progress; older is not.
4. A marker `{"completedAt": "2025-11-03T08:30:00.000Z", "version": 1}` reads completed at that time
   and is never taken over.
5. Completion after a claim: state completed, not in progress; further claims fail.
6. Session start, TUI, not forced, empty state → widget `omo-onboarding` set; with a completion
   record → no widget.
7. Before-agent-start trigger `extension` or `delivery` → no message and no claim; trigger `prompt`
   → `omo-onboarding:context` message whose content starts with `Answer fully;`; a second prompt in
   the same branch → nothing.
8. Forced: `--onboard` set → session start sends `omo-onboarding:bootstrap` (hidden, triggers a
   turn, follow-up); a later prompt in the same process gets the non-forced opening.
9. Preview event returns the same content as the following real event and leaves the state dir
   unchanged and the history scan not started.
10. Each unusable end (no messages; stop reason error; aborted; refusal stop details; aborted flag)
    releases the claim after settle; a `willRetry` end keeps it until settle; a good end writes
    `onboarding-completion`.
11. Abort, shutdown, and a rejected input before start each release; afterwards the next prompt
    claims again.
12. History: a claim alone starts no history; after consent from the claiming session, with fixture
    homes containing two recent Claude transcripts, the hidden
    `omo-onboarding:history` message is sent with `trigger_turn: false` and `NextTurn`; with empty
    homes nothing is sent. Await the send through the message-actions fake, not a sleep.
13. `onboarding_session_history` param validation (empty root, 0, 366, 1.5, extra key, non-object
    all rejected); fixture scan writes `digests.jsonl` and the output lists the source counts, the
    project and the digests header naming the file.
14. `onboarding_understand` without `consent: true` → error, the fake model was never called; with
    consent and a fake model returning three facts each citing two sessions → output first line
    `understanding <id>`, a `3 candidate facts (nothing is saved yet):` line and three `- [..]` lines;
    a fake model failing twice → `fallback: "scan_only"`.
15. `onboarding_memory_apply`: unknown id, unknown candidate, empty selection, memory off, committed
    (fake applier receives exactly the selected records once; text has the 10-char sha), and a
    non-committed outcome text starting `Not written (`.
16. RPCs: get on empty → `{completed:false, completedAt:null, inProgress:false}`; complete → completed
    with a string time; reset → back to all-false and the pending run is cleared.
17. Disable flag set → no widget, no context message, no claim.

### 4.14 Real-surface check

With a temp `MAHO_CODING_AGENT_DIR` and a working model: `mhc` shows the welcome line under the
editor; the first prompt gets a normal answer followed by a one-line tour offer;
`<agent dir>/omo-senpi/omo-native/onboarding-completion` exists after the turn settles;
`mhc --onboard` in a new run makes the assistant speak first with a greeting; asking to look at past
sessions calls `onboarding_session_history` (visible tool card listing projects and the
`digests.jsonl` path).

---

## 5. D8 — fallback-architect

### 5.1 Behaviour to restore

When the main session falls back to another model because a model of the Claude Fable 5 family
refused or was policy-blocked, the agent is told how to keep top-tier reasoning available through the
`architect` task category, and the user sees a notice.

**Refusal tracking.** On every `message_end` of an assistant message, set a session-local flag
*refusal pending* to whether that message is refusal-like, overwriting the previous value.
Refusal-like = stop reason `error` or `toolUse`, and either the message has stop details
(`AssistantStopDetails::Refusal` or `::Sensitive`, HEAD `crates/maho-ai/src/types.rs:966-974`) or its
error message matches the provider's usage-policy block text (case-insensitive: "This request
triggered restrictions on … and was blocked under Anthropic's Usage Policy" — the provider's public
error wording). Other roles and other stop reasons are not refusal-like.

**Fable 5 family** = the model id (after any `provider/` prefix) starts with `claude-fable-5`
(covers `claude-fable-5`, `-5-1`, `-5-2`, `-5-5`; see Q6).

**On `model_select`** (HEAD `ModelSelectSource`, `crates/maho-ext-api/src/types.rs:3119-3125`):
1. Disable flag `--omo-senpi-fallback-architect-disabled` set → nothing.
2. New model in the Fable 5 family, or source `FallbackRevert` → clear *active* and *refusal pending*.
3. Source not `Fallback`, previous model absent or not in the family, or no refusal pending → nothing.
4. The `architect` category is not available → record a log event (`fallback_architect`,
   `action: skipped`, `reason: category_inactive`), clear refusal pending, stop. Available =
   `categories.architect` exists in the merged config view and is not `disable: true`; or, when the
   config does not name it, the task layer can resolve a category named `architect` to an available
   model (built-in categories come back with A6).
5. Otherwise, with `from` = previous `provider/id` and `to` = new `provider/id`:
   - send a hidden custom message `omo-fallback-architect:directive` (display false, default
     delivery: rides with the next turn). Write it fresh; do not model it on the earlier build's
     directive. Required facts only: the session switched from `from` to `to` because `from`
     declined; `task` with category `architect` gives access to a stronger reasoning model for
     hard sub-problems; that model receives none of this conversation, so a request to it must carry
     everything it needs; whether that model belongs to the same family as `from` (family test
     above), and that it too may decline requests that look sensitive, so a request should state
     its legitimate purpose. How to split or schedule such requests is left to the model;
   - send a displayed custom message `omo-fallback-architect:notice` with details `{from, to}` and
     text carrying: fallback engaged from `from` to `to`, and top-tier reasoning still available via
     the `architect` category. Register a message renderer for this type that renders from the
     details (friendly model names are optional) and falls back to a short generic line when details
     are missing;
   - remember *active* = `{from, to}`, clear refusal pending, log `action: injected`.

**On `input`** whose source is not an extension, while *active* and not disabled: send a hidden
custom message `omo-fallback-architect:reminder` (display false), a short block in your own words carrying two facts: the session is still on
`to` after `from` declined, and the `architect` category remains available. The
input itself continues unchanged.

The custom type `omo-fallback-architect:tip` existed only as an unused constant before the removal;
do not emit it (the give-me-tips skill names it; see C16).

### 5.2 Where

A new extension module in `crates/maho-model-select` (fallback-related model behaviour lives there),
registered as `factory("fallback-architect", …)`. The architect-availability test is injected as a
closure: `maho-cli` supplies one that uses the config view and, when available, the task layer's
category resolver (`crates/maho-task/src/models.rs:108` `category_names`, `:191` `choose_model`);
`maho-model-select` must not depend on `maho-task`.

### 5.3 Tests

1. Refusal predicate: error + refusal details → true; error + sensitive → true; error + usage-policy
   text → true; toolUse + usage-policy text → true; error + timeout text → false; stop → false; user
   role → false; aborted with refusal details → false.
2. Given a refusal-like message end, then a `model_select` from `anthropic/claude-fable-5-2` to
   `anthropic/claude-opus-5-5` with source `Fallback`, with architect available → exactly one
   directive (hidden) and one notice (displayed, details `{from, to}`).
3. Same with architect unavailable → no messages; refusal pending cleared (a second fallback select
   also sends nothing).
4. Source `Set` → nothing; previous model `claude-opus-5-5` → nothing; no refusal before → nothing.
5. After injection, a user input → one reminder; an extension-sourced input → none; after a
   `FallbackRevert` select → no reminder on the next input.
6. Disable flag → nothing on select and on input.
7. Directive content names `from`, `to` and the `architect` category; for `from` in the family it
   states that the consultant is in the same family (assert on the inserted model names or a
   structured flag, not on prose).

### 5.4 Real-surface check

TUI with the faux provider harness (`crates/maho-test-support`) and a `retry.fallbackChains` entry
from a `claude-fable-5-2` faux model to a second faux model, plus `categories.architect` configured:
make the first reply end with refusal stop details; the TUI shows the fallback notice card naming both
models, and the saved session file holds the hidden directive entry.

---

## 6. D9 — init-deep advisor select and `/init-deep`

### 6.1 Symptom today

HEAD's advisor (`crates/maho-context-files/src/extension.rs:72-93`, `advisor.rs:69-83`) shows one
info notice once per root and records it in `<home>/.omo/state/context-advice.json`. There is no
one-key way to run the shipped `init-deep` skill, and HEAD registers its own `/init-deep`
(`extension.rs:45-71`) with a different, in-process workflow, which also hides the bare skill alias
(`crates/maho-skills/src/extension.rs:182-192` skips names a command owns). The shipped skill stays
reachable only as `/skill:init-deep`.

### 6.2 Advisor behaviour to restore

**When it runs.** On `session_start` with reason `startup`, when the session has a UI, the working
directory is inside a git work tree, none of the opt-outs is set (`init_deep.advise: false`,
`MAHO_CONTEXT_ADVICE=0`, or flag `--omo-senpi-init-deep-advisor-disabled`), and onboarding (§4)
happened in an earlier process: the onboarding claim marker or completion record exists and its
modification time is before this process started. All git and file work runs off the event loop
(blocking thread or the host's deferred-task hook, `ExtensionContext.defer_macrotask`, HEAD
`types.rs:2551`). Errors are logged (`init_deep_advisor`, `action: failed`) and never reach the user.

Root = `git rev-parse --show-toplevel`. Repository key = lowercase hex SHA-256 of the canonical path
of the repository's git common directory (`git rev-parse --git-common-dir`, resolved against the
root), so linked worktrees share decisions.

**State (on-disk interface facts)** in `<agent dir>/omo-senpi/omo-native/init-deep-advisor-state/`,
every file one JSON object written atomically:
- `init-deep-advisor-declined-global` — `{declinedAt: <ms>}`; presence means "never anywhere";
- `init-deep-advisor-declined-projects/<key>` — `{declinedAt}`; presence means "never in this project";
- `init-deep-advisor-cooldowns/<key>` — `{until: <ms>}`; a missing, unparseable, non-numeric, negative
  or non-finite value means no cooldown;
- `init-deep-advisor-proposals/<key>` — `{lastProposedHead: <sha>, lastProposedAt: <ms>}`.

**Snapshot** written by the shipped skill: `<root>/.mhc/init-deep.json`, read from
`<root>/.omo/init-deep.json` only when the first is absent. Fields: `commitSha` (string), `fileCount`,
`loc`, `timestamp` (ms) numbers, `mode` (`local` | `committed`); unknown extra fields are allowed.
Missing → *missing*; unreadable, unparseable, wrong types, or a negative / non-finite number →
*invalid*.

**Eligibility** (nothing is shown when not eligible):
1. Global or project decline → not eligible. `now < cooldown until` → not eligible. Current HEAD sha
   equal to `lastProposedHead` → not eligible.
2. Snapshot missing → *coverage check*. Candidate directories: every directory 1 to 3 levels below
   the root, not inside `node_modules`, `.git`, `dist`, `build`, `vendor`, `.next`, `__pycache__`,
   `.venv`, `target`, `coverage` or `third_party`, holding directly at least 8 source files or at least
   500 lines in its direct source files (source extensions: ts tsx js jsx py go rs java kt swift rb
   php c cpp cs scala lua ex exs zig dart). A candidate is covered when it or any directory above it
   up to the root has an `AGENTS.md`. Eligible (trigger `coverage-gap`) when at least one candidate
   exists and uncovered ÷ all ≥ 0.5. These are the same rules the shipped onboarding skill states for
   its own AGENTS.md check, so the two must agree.
3. Snapshot invalid, or `commitSha` is not a commit object (`git cat-file -t`) → eligible, trigger
   `snapshot-invalid`.
4. Snapshot valid → *drift*: commits since (`git rev-list --count <sha>..HEAD`); touched ratio =
   files changed between the snapshot commit and HEAD (rename detection on, `AGENTS.md` files and both
   snapshot paths excluded) ÷ tracked file count; churn ratio = added + deleted lines over the same
   diff (binary entries ignored) ÷ total newline count of tracked source files; days since =
   (now − `timestamp`) ÷ 1 day. Eligible with trigger `commit-and-touch` when commits ≥ 25 and
   touched ratio ≥ 0.2; else `loc-churn` when churn ratio ≥ 0.3; else `snapshot-age` when days ≥ 120.
   (Trigger names are interface facts, written into `omo-init-deep-advisor:proposed` entries; the
   thresholds are this spec's own choice.)
   All divisions use at least 1 as the denominator.

**Proposal flow.**
1. If the editor holds a non-empty draft (`ExtensionUi::get_editor_text`, HEAD `types.rs:2498`), stop
   silently.
2. Compute eligibility; if eligible, write the proposal record (current HEAD, now) **before** any UI,
   so the same HEAD is never proposed twice even if the process dies.
3. Yield once (deferred task), then re-check the draft; a draft now → stop (the proposal stays
   recorded).
4. Show a select (`ExtensionUi::select`, HEAD `types.rs:2467`) titled with the init-deep name, with
   four options meaning, in this order: run it now; skip this time; never in this project; never
   anywhere. Timeout 45 s. Labels are the implementer's words.
5. Outcomes:
   - run now → send a hidden custom message `omo-init-deep-advisor:run` (display false, triggers a
     turn, follow-up) telling the model to read `<skills root>/init-deep/SKILL.md` with the read tool
     and follow it; then append a session entry `omo-init-deep-advisor:proposed` with
     `{repo: <key>, trigger, coverage: {missingRatio, candidateDirs, coveredDirs} | null, drift: {commitsSince, touchedRatio, churnLocRatio, daysSince} | {stale: true} | null, suggestedMode: "committed" | "local"}`
     (`committed` when the root `AGENTS.md` is tracked by git, else `local`);
   - skip, dismissal or timeout → cooldown until now + 5 days;
   - never in this project → project decline; never anywhere → global decline.

HEAD's `context-advice.json` becomes unused; leave existing files alone (no migration). The
`init_deep.*` keys keep their meaning for `mhc init-deep` (config.md / init-deep.md §6).

### 6.3 `/init-deep`

When the bundled skill root contains `init-deep/SKILL.md` (checked at registration with
`maho_skills::bundled_skills_root()`), `maho-context-files` does not register its `/init-deep` command,
so the bare skill alias expands `/init-deep [args]` exactly like `/skill:init-deep [args]` (the shipped
skill then handles its own arguments). When the skill is not shipped (dev tree without skills), keep
HEAD's in-process command unchanged. `mhc init-deep` (CLI) is not affected.

### 6.4 Where

`crates/maho-context-files/src/extension.rs` and `advisor.rs` (replace the notice path; new modules
for state, snapshot, coverage, drift); the skills root and the onboarding marker check are passed in
from `crates/maho-cli/src/cli/project_context.rs:9` so the crate needs no new heavy dependencies.

### 6.5 Tests

Use temp git repositories created by the test.
1. Coverage: three sibling dirs with 8, 9, 10 `.ts` files and no `AGENTS.md` → three candidates, ratio
   1.0, eligible `coverage-gap`; one dir with a single 600-line file is a candidate; a dir with 7
   short files is not; an `AGENTS.md` at the root covers everything (not eligible); excluded names are
   skipped.
2. Snapshot: valid at HEAD → no drift trigger; `{bad` → `snapshot-invalid`; a tree or tag sha →
   `snapshot-invalid`; legacy `.omo/init-deep.json` used only when `.mhc/init-deep.json` is absent.
3. Drift: 33 commits touching 3 of 12 tracked files → `commit-and-touch`; churn 35 % with 1 commit →
   `loc-churn`; snapshot timestamp 130 days ago → `snapshot-age`; 5 % touched and nothing else → not
   eligible.
4. Same HEAD as `lastProposedHead` → not eligible; cooldown in the future → not eligible; global or
   project decline → not eligible.
5. Proposal record is written before the select is shown (fake UI asserts the file exists when
   `select` is called).
6. Draft in the editor at either check → no select.
7. Each select answer writes the documented file (skip → `until` = now + 5 days; project decline;
   global decline; timeout = skip).
8. Run now → one hidden `omo-init-deep-advisor:run` message (trigger, follow-up) naming the skill path
   and one `omo-init-deep-advisor:proposed` entry; `suggestedMode` is `committed` when `AGENTS.md` is
   tracked.
9. Gates: no UI, opt-out key, opt-out env, disable flag, non-repo, onboarding marker missing or newer
   than process start → no git calls' effects, no state written.
10. With a skills root containing `init-deep/SKILL.md`, the command list has no `init-deep` command
    and `/init-deep --x` is rewritten to `/skill:init-deep --x`; without it, HEAD's command is present.

### 6.6 Real-surface check

In a git repo with three source directories and no `AGENTS.md`, after an earlier onboarding: start
`mhc`; a select appears; choosing the "run now" option starts a turn whose first tool call reads
`…/skills/init-deep/SKILL.md`. Typing `/init-deep` and Enter expands the shipped skill (the message
shows the skill body, as `/skill:init-deep` does).

---

## 7. D10 — bare `/<skill>` autocomplete

### 7.1 Behaviour

HEAD already rewrites `/name args` to `/skill:name args` for a loaded skill whose name no other command
owns (`crates/maho-skills/src/extension.rs:164-206`, `bare_command.rs`), but completion only offers
`skill:name`. Restore: on `session_start`, when the session has a UI, add an autocomplete provider
(`ExtensionUi::add_autocomplete_provider`, HEAD `types.rs:2169`) that wraps the current provider:

- Only when the cursor is on the first line, completion is not forced, and the text before the cursor
  is `/` followed by one or more of `a-z`, `0-9`, `-` (nothing else): take the wrapped provider's
  suggestions, then add a bare item `name` for every loaded skill whose name starts with the typed
  text, is not disabled (`disabled_skills`), and would be expanded by the bare rewrite (same decision
  as the input handler: no non-`skill:` command owns the name).
- Each bare item is placed directly before its own `skill:name` row; if that row is not on the page,
  it goes after all items. Skip a name already present as an item value. Its description is the
  `skill:name` row's description, else the command catalog entry's description.
- The page prefix is the wrapped provider's prefix, else `/<typed>`.
- Everything else (other lines, forced completion, `@` file search, applying a completion, mention
  ranges, trigger characters) is delegated unchanged.
- If the command catalog cannot be read, suggest nothing extra (same as the input handler's rule).

### 7.2 Where

`crates/maho-skills/src/extension.rs` (session-start registration) and a new module for the wrapper
using `maho_tui::autocomplete` types; the skill list comes from
`ctx.get_system_prompt_options().skills`, commands from `runtime.session_actions().get_commands()`.

### 7.3 Tests

1. Typed `/rel` with skills `release-notes`, `release-check` and inner items `skill:release-check`,
   `skill:release-notes` → items `release-check, skill:release-check, release-notes, skill:release-notes`.
2. A name owned by a command (`init-deep` while that command is registered) is not suggested.
3. A disabled skill is not suggested.
4. Cursor on line 2, forced completion, `/rel x` (space), or `/REL` → the wrapped result unchanged.
5. Typed prefix matching no skill → wrapped result unchanged; no inner page and a match → a page with
   prefix `/rel`.
6. Description copied from the `skill:` row.

### 7.4 Real-surface check

In the TUI type `/ul`: the popup lists `ulw-plan` directly above `skill:ulw-plan` (and the same for
other matching skills); choosing it inserts `/ulw-plan `.

---

## 8. D11 — `OMO_SENPI_SKILLS_ROOT`

### 8.1 Behaviour

`OMO_SENPI_SKILLS_ROOT` is accepted as a third, lowest-priority name for the bundled skill root
override: `MAHO_SKILLS_ROOT`, then `OMO_BUNDLED_SKILLS_DIR`, then `OMO_SENPI_SKILLS_ROOT`; the first
non-empty value is used, with the same validation (absolute, listable directory) and the same
once-per-process notice naming the variable when invalid, then the executable-sibling fallback
(HEAD `crates/maho-skills/src/root.rs:147-177`).

Documentation and packaging switch to the current name: `docs/configuration.md:142` documents
`MAHO_SKILLS_ROOT` and lists the two older names as accepted aliases; `tools/package-native.mjs:585`
records `MAHO_SKILLS_ROOT` as the loader env; the staged manifest follows from that. (The
`assets/omo-latest/README.md` / `PROVENANCE.md` / `manifest.json` lines citing deleted files are
refreshed by the next asset staging; they are not code.)

### 8.2 Where

`crates/maho-skills/src/root.rs` (constant next to `:11-13`, `override_value` at `:150-158`).

### 8.3 Tests

1. Only `OMO_SENPI_SKILLS_ROOT=<valid dir>` → that dir.
2. `OMO_BUNDLED_SKILLS_DIR` and `OMO_SENPI_SKILLS_ROOT` both valid → the former.
3. `OMO_SENPI_SKILLS_ROOT=relative/x` → notice naming `OMO_SENPI_SKILLS_ROOT` once, sibling fallback.
4. Empty value → ignored.

### 8.4 Real-surface check

`OMO_SENPI_SKILLS_ROOT=/tmp/skills-x mhc` with `/tmp/skills-x/demo/SKILL.md` present: `/skill` lists
`demo`.

---

## 9. D12 — legacy openagent config merge and startup notices

### 9.1 What was removed

1. Startup import plan `2026-07-opencode-config-unification` (migration id is an interface fact): it
   merged `oh-my-openagent.jsonc`, `oh-my-openagent.json`, `oh-my-opencode.jsonc`,
   `oh-my-opencode.json` from OpenCode config roots (`OPENCODE_CONFIG_DIR`, `$XDG_CONFIG_HOME/opencode`
   or `~/.config/opencode`, the OpenCode desktop app's config dirs, `%APPDATA%\opencode` on Windows,
   their `profiles/<name>/` subdirectories, and `.opencode/` in the working directory and its
   parents) into the `[opencode]` block of `~/.omo/omo.jsonc`, moving the sources to backups.
   Its contract is already written in `config.md` §12.2 (with the recommendation not to implement it).
2. Startup notice `2026-09-opencode-routing-notice`: a one-time warning listing OpenCode-edition
   agent/category model settings that the native harness ignores, pointing to `omo setup`.
3. Startup notice for Devin: a warning listing `devin/` selectors in `categories.*` / `agents.*`
   (`model`, `models[*]`, `fallback_models`) that name a SWE-2 lane Devin does not serve, and the lanes
   it does serve (`swe-2-medium`, `swe-2-high`, `swe-2-max`).

### 9.2 Recommendation

- **Do not restore the merge (1) or the routing notice (2) as they were.** mhc never reads `[opencode]`
  (config.md §12.2, Q3), the routing notice points to an importer that does not exist in mhc, and the
  repository owner has said OpenCode support is not needed. Instead add one **detection-only startup
  notice**: when any of the four legacy file names exists in the roots above, warn once (per
  distinct set of found paths, remembered by adding the marker id `2026-12-opencode-files-detected` to
  `_migrations` of the user `omo.jsonc`, like other content-gated plans) that these files are not read
  by mhc, list their paths, and say that settings to keep belong in `~/.omo/omo.jsonc`. No file is
  moved or merged. If the owner prefers the full merge, implement config.md §12.2 as written there.
- **Restore (3)** through the advisory hook config.md §13 already defines: supply the predicate
  "selector `devin/<id>` (case-insensitive provider, reasoning suffix after `:` or `(` ignored) where
  `<id>` starts with `swe-2` and is not one of `swe-2-medium`, `swe-2-high`, `swe-2-max`" and the
  served-lane list. The warning names each offending selector with its config path (for example
  `categories.quick.models[1]`) and the served lanes.

### 9.3 Where

`crates/maho-config/src/migrate/plans.rs:146-207` (detection plan, if accepted) and
`crates/maho-config/src/ext/notices.rs:33-85` (`compute_notices`: the provider advisory and the
detection notice; the predicate lives in `crates/maho-config`, since it only reads selectors).

### 9.4 Tests

1. Given `~/.config/opencode/oh-my-opencode.json`, then one warning names that path and nothing is
   moved; a second start with the same file → no warning; adding a second file → warning again.
2. `OPENCODE_CONFIG_DIR=/x/profiles/work` with a legacy file in `/x/profiles/work` → detected.
3. Given `categories.review.models = ["x/y", "Devin/swe-2-mini"]` and
   `agents.helper.fallback_models = ["devin/swe-2-max"]`, then one warning naming
   `Devin/swe-2-mini` with path `categories.review.models[1]` and the three served lanes;
   `devin/swe-2-medium(high)` → not reported; `openrouter/swe-2-mini` → not reported.

### 9.5 Real-surface check

With `~/.config/opencode/oh-my-openagent.jsonc` present, `mhc` shows a startup warning naming it;
with `"categories": {"quick": {"model": "devin/swe-2-lite"}}` in `~/.omo/omo.jsonc`, `mhc` shows the Devin
warning.

---

## 10. D14 and A17 — `mhc doctor` checks

### 10.1 Current state

HEAD `crates/maho-doctor/src/lib.rs:51-140` prints the configuration sources, configuration problems
(PASS / WARN) and the model-profile resolution; `crates/maho-cli/src/cli/doctor_mit.rs:13-30` runs it.
The config-load check therefore already exists (keep it). Missing: project trust, credentials storage,
task-category coverage, the ast-grep program, and package integrity.

### 10.2 Output rules

Lines keep HEAD's convention: section titles as plain lines, details indented, verdict lines start with
`PASS `, `WARN ` or `FAIL `. Exit code 1 when any line starts with `FAIL `, else 0 (HEAD reports
`failed` only for an unknown profile; extend it to every FAIL line). Sections in this order:
Configuration (existing), Model profile (existing, with §2.4), Project trust, Credentials, Task
categories, ast-grep, Package. Update `doctor_mit.rs` USAGE and `help.txt:18` to name the checks.

### 10.3 Checks

**Project trust.** If the working directory has no project-local resources that need trust
(`maho_core::trust_manager::has_trust_requiring_project_resources(cwd, home)`, HEAD
`crates/maho-core/src/trust_manager.rs:305`) → PASS saying none require trust. Else read
`<agent dir>/trust.json` (`read_trust_file`, `:181`) and take the nearest entry for the cwd
(`find_nearest_trust_entry`, `:107`): trusted → PASS; not trusted → FAIL saying the project is not
trusted; no decision → WARN; store unreadable or invalid → WARN.

**Credentials storage.** `<agent dir>/auth.json` absent → PASS (no stored credentials). Present →
parse with `maho_core::auth_store_load_error::parse_auth_document` (HEAD `:111`), then
`auth_storage::repair_poisoned_pool_slots` (`crates/maho-core/src/auth_storage.rs:293`) in memory
only; parse failure → FAIL saying the credential store is invalid (never print its content); success →
PASS with the number of providers stored. The doctor never writes `auth.json`.

#### 10.4 Task-category coverage (A17)

Build the available model list from credentialed models (as `available_models()` does,
`lib.rs:20-48`). The categories checked are the enabled configured ones
(`maho_task::models::category_names`) plus the built-in categories once A6 restores them. For each,
resolve with the task layer's chooser (`crates/maho-task/src/models.rs:191` `choose_model`, without a
parent fallback). Then:
- all usable → `PASS task categories: all N usable with your connected providers`-style line (count
  required; wording free);
- otherwise one WARN summary with usable count, total and the usable names, plus one WARN per unusable
  category that names it and gives the cause and fix: none of its chain's providers is connected (list
  them; fix: `/login <provider>` or pin `categories.<name>.model`); connected providers serve none of
  its models (fix: pin `categories.<name>.model`); only a provider its chain does not list serves the
  model (name that provider and the exact opt-in `categories.<name>.model = "<provider>/<model>"`);
- no categories at all → PASS saying none are configured;
- a provider that could not be registered → a WARN naming it (no secret text).

**ast-grep.** Resolve with `maho_ast_grep::resolve(&Toolchain::from_env())`
(`crates/maho-ast-grep/src/resolve.rs:213`, `:69`): found → PASS with the path (and where it was
found when the resolver reports it); not found → WARN saying the ast-grep tools are unavailable, naming
`OMO_AST_GREP_SG_PATH` (interface fact), followed by the resolver's install hints (`:127`) as indented
lines. Never FAIL.

**Package integrity.** Runs in `maho-cli` (the doctor library does not know the install layout).
Directory = the running executable's directory. `manifest.json` absent → WARN that the manifest is
unavailable (normal for a development build). Unreadable or invalid JSON → FAIL. No `executables`
array → FAIL. For each entry: a path that is not a safe relative package path (reuse
`crates/maho-cli/src/native_update/manifest.rs:36` `relative_path`) → FAIL; otherwise compare the
file's SHA-256 (reuse `manifest.rs:77` `sha256`) with the entry's `sha256` (case-insensitive) →
`PASS native executable: <path>` or `FAIL native executable: <path>` (missing file is FAIL).

### 10.5 Where

- `crates/maho-doctor/src/lib.rs`: new sections in `build_report` (add dependencies `maho-task` and
  `maho-ast-grep`; neither depends on `maho-doctor`). Make filesystem/env inputs injectable for tests
  (agent dir, home, toolchain).
- `crates/maho-cli/src/cli/doctor_mit.rs`: append the package section and compute the exit code over
  all lines.
- The interactive `/doctor` (same report) gets the new sections automatically.

### 10.6 Tests

1. Trust: no project resources → PASS; `.omo/omo.jsonc` in cwd with no trust entry → WARN; entry
   false → FAIL and exit 1; entry true → PASS; invalid `trust.json` → WARN.
2. Credentials: no file → PASS; `{not json` → FAIL and the output does not contain the file's
   content; valid with two providers → PASS naming 2.
3. Categories: config with `categories.quick.model = "openai/gpt-x"` and available
   `["openai/gpt-x"]` → PASS all 1 usable; available empty → WARN 0 of 1 plus a line naming `quick`
   and the pin key; disabled category not counted.
4. ast-grep: toolchain override to a fake program printing `ast-grep 0.30.0` → PASS with that path;
   empty toolchain → WARN naming `OMO_AST_GREP_SG_PATH` (the test builds the toolchain by hand, so it
   needs no real program).
5. Package: temp dir with `manifest.json` listing `mhc` with the right hash → PASS line; flip one byte
   → FAIL line and exit 1; entry path `../outside/mhc` → FAIL; no manifest → WARN.

### 10.7 Real-surface check

From an installed build: `mhc doctor` in a project with `.omo/omo.jsonc` that was answered "not
trusted" prints `FAIL` in the Project trust section and exits 1 (`echo $?`); after corrupting one byte
of a copied install's `mhc-launcher`, running that copy's `mhc doctor` prints
`FAIL native executable: mhc-launcher`; on a machine without ast-grep the ast-grep section shows the
WARN with install hints.

---

## Leak self-check

- No fenced code block from the SUL tree; the file has no code blocks at all.
- No sentence translates or paraphrases a SUL comment or prompt. Prompt-like content (context
  openings, directive, reminder, history line, understanding step) is given as required facts only;
  the only literal strings are those the shipped skills quote and that the runtime must therefore
  produce (`Answer fully;`, `Follow <root>/onboarding/SKILL.md. Tour using their message.`,
  `understanding <id>`, the candidate line shape, `Not written (`, `Onboarding scan `,
  `Value summary: `, the migration-inventory prefix), marked as interface facts.
- Tables or lists that mirror SUL data, each marked as an interface fact or owner decision:
  the built-in lane table (§2.2, owner-confirmed product data that is the regression itself;
  provider groups equal MIT `maho-ext-recommended-models` lists); file names and JSON keys of the
  onboarding and advisor state (§4.3, §6.2, on-disk compatibility); RPC methods and wire keys
  (§4.11, client compatibility); the coverage-gate thresholds and excluded names (§6.2, identical to
  the rules the shipped onboarding skill publishes); the Devin served lanes (§9, provider facts). The
  drift thresholds (§6.2) and the onboarding bounds (§4.7–§4.9, marked "suggested") reproduce old
  observable behaviour and are flagged here for the reviewer.
- Proposed internal identifiers are neutral (tour module, fallback-architect extension, declared
  providers); OmO-origin names appear only where they are externally visible (`omo-onboarding:*`,
  `omo-fallback-architect:*`, `omo-init-deep-advisor:*`, `omo.onboarding.*`, `--omo-senpi-*-disabled`,
  `omo-senpi/omo-native`, `OMO_SENPI_SKILLS_ROOT`, `OMO_AST_GREP_SG_PATH`).
- OmO-original features (onboarding tour, fallback-architect, init-deep advisor) are present by the
  repository owner's explicit decision recorded at the top of this file.

## Open questions

- **Q1 (D2)** Keep HEAD's extra rungs (`glm-5.3` at the end of `daily-normal`, `claude-opus-5-5` @ high
  at the end of `daily-heavy`, `gpt-6.1-sol` @ high in `geeky-heavy`) as trailing rungs after the
  restored ones, or drop them as §2.2 does? And confirm the gated `claude-fable-5-5` rung goes first in
  `daily-heavy`.
- **Q2 (D3)** Should an environment switch (for example `MAHO_DEBUG_EXTENSIONS=1`) mirror these log
  records to stderr for debugging? Not specified; default is never.
- **Q3 (D4)** Does any client (the desktop app, Ferryx) still call `omo.onboarding.scan / apply /
  understand / projects / sessions`? If none, Phase B is dropped and those method names stay
  unregistered.
- **Q4 (D4)** The skill's §5 (carry over another agent's setup) relies on an importer named
  `omo setup` and on a scan block / migration inventory. mhc has no importer. Build one in
  `maho-onboarding` (then emit the inventory and scan block, §4.6.3), or rewrite that part of the skill?
  The skill also names a `memory` tool and `/remember` that HEAD lacks (C16, other owner).
- **Q5 (D4)** Should the tour also run in RPC sessions with a UI (desktop), as the state RPCs suggest?
  This spec keeps the old rule: TUI only for the widget and bootstrap; the context message requires a UI
  and an interactive session kind.
- **Q6 (D8)** The old code compared the previous model id to exactly `claude-fable-5`, which current
  Fable ids (`claude-fable-5-2`, …) never equal, so the feature could not fire. This spec uses the
  family prefix. Confirm. Also: with no `architect` category configured and A6 not yet restored, the
  feature stays silent; acceptable?
- **Q7 (D9)** Should the advisor also run when the onboarding marker is absent (installs that skipped
  the tour, or users of `--omo-senpi-onboarding-disabled`)? The old gate never proposed in that case.
- **Q8 (D12)** Accept the detection-only notice instead of the merge and the routing notice?
- **Q9 (D14)** Keep "project not trusted" as FAIL with exit 1 (old behaviour), or make it WARN so
  scripts that run `mhc doctor` in untrusted checkouts do not fail?
- **Q10** The defect list writes "A17 (=D8)"; the doctor task-category check matches D14 and is
  covered in §10.4. Confirm D8 (fallback-architect) is a separate item.

## Leak review (2026-12-10)

Reviewer: clean-room spec reviewer (separate session from the writer). Compared against
`crates/omo/components/maho-omo-{model-profile,onboarding,fallback-architect,init-deep-advisor,skill-commands,config-startup}/**`
and `crates/omo/senpi-task/src/category/prompts.rs` in the pre-removal tree. Owner exception
applied: flags, tool names, custom message types, RPC names, file names, config keys and env vars are
interface facts; strings the shipped onboarding skill quotes are interface facts.

| Checklist item | Result |
| --- | --- |
| No fenced code block from the SUL tree | pass (no fenced code) |
| No translation/paraphrase of SUL comments, doc comments or prompts | **fixed**: §5.1 directive facts followed the old fallback-architect directive step by step (split into parts, one self-contained query per part, parallel background consultations, the "same model that just refused" clause, security/biology sensitivity, split a refused query into smaller benign sub-questions), and the reminder restated it; both are now short fact lists with an instruction to write fresh text, and test 7 no longer asserts on prose. The quoted onboarding openings (`Answer fully;`, `Follow <root>/onboarding/SKILL.md. Tour using their message.`), the migration-inventory prefix, `Onboarding scan `, `Value summary: `, `understanding <id>`, the candidate-line shape and `Not written (` are verbatim old strings, but the shipped skill (`assets/omo-latest/skills/onboarding/SKILL.md`) quotes them and matches on them, so they stay as marked interface facts. The usage-policy error text in §5.1 is the provider's public error wording, not SUL text. |
| No SUL constant table mirrored row-for-row unless marked | **fixed / marked**: (1) the §2.2 lane table equals the old built-in profile table row for row; kept by owner decision (Q1) and now explicitly marked as an interface fact / owner-approved product data. (2) The "suggested" onboarding bounds equalled the old constants one for one (history 10 s / 12 sessions / 14 days / 160 chars; scanner 32 KiB / 1 MiB / 4 KiB / 5000 / 30 days; 40 shown projects and digests; understanding 12 facts / 90 s / 15 s / 240 KiB; 12-char sha; 24 h ownerless claim); replaced with new values (8 s / 10 / 21 days / 140; 16 KiB / 2 MiB / 6 KiB / 4000 / 45 days; 30; 10 / 120 s / 20 s / 256 KiB; 10-char sha; 12 h). (3) The §6.2 drift thresholds, cooldown and select timeout equalled the old advisor constants (30 commits, 0.15, 0.25, 90 days, 7 days, 60 s); replaced with 25, 0.2, 0.3, 120 days, 5 days, 45 s and the tests adjusted. The coverage-gate thresholds (8 files, 500 lines, 0.5, excluded directory names, extensions) are kept because the shipped onboarding skill publishes the same rule and the two must agree. |
| No SUL test vectors reused as test values | **fixed**: the old-format marker `2026-01-01T00:00:00.000Z` (old claim-owner test), `2 candidate facts (nothing is saved yet):` (old onboarding runtime test), `Handle with care.` (old profile resolve test), the Devin vectors `devin/swe-2-low (categories.quick.model)`, `devin/swe-2-high:max` and `devin/swe-2` (old startup-notice and family-detector tests), the `/ul` + `ulw-plan`/`ulw-loop` autocomplete vector (old skill-commands tests) and `../x`; all replaced with new values. Model ids and single-model availability lists in §1/§2 tests are dictated by the lane table (interface data) and stay. |
| No proposed identifier is an OmO-internal name | pass (tour module, declared providers, fallback-architect extension; legacy names only where externally visible) |
| OmO-original features | present by owner exception only (onboarding tour, fallback-architect, init-deep advisor) |

Changes made: §2.2 marking; §4.3, §4.7, §4.8, §4.9 bounds; §4.13 tests 3, 4, 14, 15; §5.1 directive
and reminder; §5.3 test 7; §6.2 drift thresholds, timeout and cooldown; §6.5 tests 3 and 7; §7.3
tests 1, 4, 5; §2.5 test 7; §9.4 test 3; §9.5 check; §10.6 test 5.
