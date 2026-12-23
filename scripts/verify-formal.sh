#!/usr/bin/env bash
# Formal checks: the TLA+ models under formal/tla, a replay of recorded approval-gate calls against
# their model, and the Kani proofs. What they do and do not cover: formal/README.md.
#
# Usage: scripts/verify-formal.sh [tla|trace|kani]...   (default: all three)
#
# Needs java and tla2tools.jar (TLA_JAR, default ~/.local/lib/tla/tla2tools.jar), python3 and
# cargo-kani. Logs go to target/formal/. Exits non-zero on the first failure.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

TLA_JAR=${TLA_JAR:-$HOME/.local/lib/tla/tla2tools.jar}
OUT=$PWD/target/formal
KANI_CRATES=(maho-approval-gates maho-gateway maho-tool-child maho-rpc maho-server)
mkdir -p "$OUT"
# TLC looks for imported modules next to the spec, and the recorded trace is generated into $OUT.
cp formal/tla/*.tla "$OUT/"

# tlc <module> <config> <log>: prints nothing, returns TLC's exit code.
tlc() {
  local meta rc=0
  meta=$(mktemp -d "$OUT/meta.XXXXXX")
  java -Djava.io.tmpdir="$meta" -XX:+UseParallelGC -Xmx2g -cp "$TLA_JAR" tlc2.TLC \
    -workers auto -metadir "$meta" -noGenerateSpecTE \
    -config "$PWD/$2" "$OUT/$1.tla" >"$3" 2>&1 || rc=$?
  rm -rf "$meta"
  return "$rc"
}

fail() {
  echo "FAIL $1 (log: $2)" >&2
  tail -n 25 "$2" >&2
  exit 1
}

expect_holds() {
  local log=$OUT/$1.log
  tlc "$1" "formal/tla/$1.cfg" "$log" || fail "$1" "$log"
  grep -q 'Model checking completed. No error has been found.' "$log" || fail "$1" "$log"
  echo "ok   $1: $(grep -oE '[0-9,]+ distinct states found' "$log" | tail -n 1)"
}

# The model with its bug switched on must break an invariant the config names, other than TypeOK. Any
# other failure (a config error, a deadlock) says nothing about the invariant.
expect_violation() {
  local cfg=formal/tla/$1_Neg.cfg log=$OUT/$1_Neg.log violated
  if tlc "$1" "$cfg" "$log"; then fail "$1 with its bug (nothing was violated)" "$log"; fi
  violated=$(sed -nE 's/^Error: Invariant ([A-Za-z]+) is violated.*/\1/p' "$log" | head -n 1)
  if [[ -z $violated || $violated == TypeOK ]] || ! grep -qx "INVARIANT $violated" "$cfg"; then
    fail "$1 with its bug (wrong failure)" "$log"
  fi
  echo "ok   $1 with its bug: $violated is violated"
}

run_tla() {
  local cfg module
  for cfg in formal/tla/*_Neg.cfg; do
    module=$(basename "$cfg" _Neg.cfg)
    expect_holds "$module"
    expect_violation "$module"
  done
}

run_trace() {
  local events=$OUT/ApprovalGates.ndjson
  rm -f "$events"
  MAHO_TLA_TRACE_FILE=$events \
    cargo test -p maho-approval-gates --features tla-trace -- --test-threads=1
  python3 scripts/ndjson-to-tla-trace.py "$events" ApprovalGatesTraceData \
    "$OUT/ApprovalGatesTraceData.tla"
  expect_holds ApprovalGatesTrace
}

run_kani() {
  local crate
  for crate in "${KANI_CRATES[@]}"; do
    cargo kani -p "$crate" --lib --output-format terse >"$OUT/$crate.kani.log" 2>&1 \
      || fail "kani $crate" "$OUT/$crate.kani.log"
    echo "ok   kani $crate: $(grep -E '^Complete' "$OUT/$crate.kani.log")"
  done
}

(($#)) || set -- tla trace kani
for part in "$@"; do
  case $part in
    tla | trace | kani) "run_$part" ;;
    *) echo "unknown part: $part" >&2; exit 2 ;;
  esac
done
