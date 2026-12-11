#!/bin/bash
set -u -o pipefail
BIN="${1:?usage: run-qa.sh <path-to-mhc> [tag]}"
HERE="$(cd "$(dirname "$0")" && pwd)"
# Per-check logs and TUI captures are run outputs, never written into this tracked directory:
# QA_OUT wins, else the gate's evidence root $E, else a fresh temp dir.
if [ -n "${QA_OUT:-}" ]; then
  OUT="$QA_OUT"
elif [ -n "${E:-}" ]; then
  OUT="$E/run-qa"
else
  OUT="$(mktemp -d)/run-qa"
fi
mkdir -p "$OUT"
cd "$HERE"
TAG="${2:-$(git -C "$HERE" rev-parse --short HEAD 2>/dev/null || echo unknown)}"
echo "QA tag: $TAG"
echo "QA output: $OUT"

status=0
for check in qa-help-flags qa-import-omo qa-loopback-print qa-rpc-ids; do
  echo "=== $check ==="
  timeout 180 bun "$check.mjs" "$BIN" 2>&1 | tee "$OUT/$check-$TAG.log"
  ps=( "${PIPESTATUS[@]}" ); rc=${ps[0]}; tee_rc=${ps[1]}
  echo "$check EXIT=$rc TEE=$tee_rc"
  if [ "$rc" -ne 0 ] || [ "$tee_rc" -ne 0 ]; then status=1; fi
done

for geom in 80x24 120x36 200x50; do
  cols=${geom%x*}; rows=${geom#*x}
  echo "=== qa-tui-pty $geom ==="
  QA_TUI_COLS=$cols QA_TUI_ROWS=$rows \
    timeout 300 bun qa-tui-pty.mjs "$BIN" "$OUT/tui-pty-$TAG-$geom" 2>&1 | tee "$OUT/qa-tui-pty-$TAG-$geom.log"
  ps=( "${PIPESTATUS[@]}" ); rc=${ps[0]}; tee_rc=${ps[1]}
  echo "qa-tui-pty-$geom EXIT=$rc TEE=$tee_rc"
  if [ "$rc" -ne 0 ] || [ "$tee_rc" -ne 0 ]; then status=1; fi
done

echo "QA_ALL_EXIT=$status"
exit "$status"
