# session2 residual QA harness

Tracked copy of the session2-residual harness-v2 (originally kept under the gitignored local
evidence tree, derived from the frozen session2-final harness at candidate HEAD
`e57e1bd26760340d2b7640b917af557b2eb86e83`). It lives here so the residual gate depends only on
tracked files.

## Contents

| File | Provenance |
| --- | --- |
| `qa-loopback-lib.mjs` | byte-identical copy of session2-final |
| `qa-loopback-print.mjs` | byte-identical copy |
| `qa-rpc-ids.mjs` | byte-identical copy |
| `qa-help-flags.mjs` | byte-identical copy |
| `qa-import-omo.mjs` | byte-identical copy |
| `run-qa.sh` | locates its own directory for the git tag and writes per-check logs and TUI captures to `$QA_OUT`, else `$E/run-qa`, else a temp dir (never into this tracked directory) |
| `qa-tui-pty.mjs` | copy + ONE documented change (below) |
| `tui-driver.mjs` | new: causal interactive driver (gated stream, steer, abort, resize, theme display) |
| `png-render.mjs` | new: same-geometry PNG rasterization of a rendered terminal grid |
| `README.md` | this file |

## The single qa-tui-pty.mjs change

`QA_TUI_MODE` env (default `regular`) selects the pinned TUI mode: when `fullscreen`, the harness
passes `--tui-mode fullscreen` to the binary and records `mode` in `metadata.json`. Everything
else (ready predicate, streaming UTF-8 decoder, waiters, cleanup, exit handling) is unchanged.

## tui-driver.mjs

`bun tui-driver.mjs <mhc> <out-dir> <cols> <rows> <regular|fullscreen> [themePath] [themeName]` drives the
real TUI in a PTY against a GATED loopback provider and writes `evidence.json` with causal booleans:
idle startup, a typed prompt, the first streamed delta observed while the turn is held (working
indicator present), steer echoed while working, abort clearing busy, a released turn completing to
the idle prompt, a resize reflow, and — when a theme is passed — the custom accent truecolor
rendered or the malformed-theme fallback diagnostic. Every wait is an observed screen state with a
bounded timeout; xterm write callbacks are awaited before the buffer is read.

## png-render.mjs

`bun png-render.mjs <grid-text-file> <cols> <rows> <out-png> [out-json]` builds an SVG of the
stripped grid at a fixed 8x16 px cell and rasterizes it with `rsvg-convert`, so the PNG geometry is
exactly `cols*8 x rows*16`. It writes a `pngSha256`/`sourceSha256` metadata sidecar and fails
(never skips) when `rsvg-convert` is unavailable. The raw `terminal-ansi.txt` remains the
authoritative artifact; the PNG is a derived rasterization.

## Consumers

`tools/residual-qa.mjs` (scenario drivers), `tools/run-session2-residual-gate.mjs` (gate runner),
`tools/hg-v-eval.mjs` and `tools/hg-v-mcp.mjs`. The gate's requirement template is
`tools/qa/session2-requirements-manifest.json`.

## Status

The originals ran in the task-19 gate; no file here has been re-executed since it was vendored.

## Repair (2026-10-05, branch residual/session2-20261005-qa-repair)

Source-only driver repair against the task-19 gate findings. `tui-driver.mjs` now reads the xterm
color mode from `isFgRGB()/isBgRGB()` and `isFgPalette()/isBgPalette()` (`getFgColor()` already
returns a decoded palette index or `0xRRGGBB`, so a mode nibble of the returned value is always 0)
and always emits `reply-cells.json`, so the derived PNG is color-faithful. `tools/residual-qa.mjs`
binds `sha` and certifies the executed `--binary` against the bound artifact
(`binary_actual_sha256`/`staged_sha256`/`provenance_sha256`/`binary_matches_staged`/`binary_verified`)
in the QA summary, fixes the registry `proc`-not-defined cleanup path, sends the pinned RPC `Prompt`
frame (`message`, not `prompt`) and correlates the exact NDJSON frames (response id + assistant
`text_delta` reply + `agent_settled`) with the recording loopback proving it saw the unique prompt
before closing stdin, gives the server scenario a candidate-consistent offline provider, and derives
the custom theme document from the candidate's own `dark.json`. Contract + causal proof +
teardown/restore notes: `qa-repair-receipt.md`.
