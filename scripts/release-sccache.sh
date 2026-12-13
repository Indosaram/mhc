# Sourced by release-linux.sh and release-macos.sh (release-windows.ps1 does the same inline).
#
# A release build gets its own sccache server on a private port. The shared server on the
# default port also serves interactive sessions, and it has died or hung mid-release: on
# Windows the build froze for an hour, on Linux every crate after the crash fell back to a
# slow local compile behind a timeout. The release server never idles out (sccache's idle
# timer only counts request arrivals, so a long crate could outlive it) and is stopped by
# release_sccache_stop, which the build scripts also run on exit.
#
# It also compiles every crate on this host: cargo runs at most one job per local core, so
# sccache-dist cannot add parallelism, only network round trips and a dependency on shared
# workers. The wrapper reads SCCACHE_WRAP_CONF in place of its default (dist) config; the
# wrapper must also leave an already-set SCCACHE_SERVER_PORT and SCCACHE_IDLE_TIMEOUT alone.

sccache_wrapper=""

release_sccache_wrapper() {
  if [ -n "${RUSTC_WRAPPER:-}" ]; then
    printf '%s' "$RUSTC_WRAPPER"
    return
  fi
  sed -n 's/^[[:space:]]*rustc-wrapper[[:space:]]*=[[:space:]]*"\(.*\)"[[:space:]]*$/\1/p' \
    "${CARGO_HOME:-$HOME/.cargo}/config.toml" 2>/dev/null | head -n 1
}

release_sccache_start() {
  local wrapper
  wrapper=$(release_sccache_wrapper)
  case "$(basename "${wrapper:-none}")" in
    sccache*) ;;
    *) return 0 ;;
  esac
  export SCCACHE_SERVER_PORT="${MHC_RELEASE_SCCACHE_PORT:-4237}"
  export SCCACHE_IDLE_TIMEOUT=0
  export SCCACHE_ERROR_LOG="${TMPDIR:-/tmp}/mhc-release-sccache.log"
  export SCCACHE_WRAP_CONF="${TMPDIR:-/tmp}/mhc-release-sccache.toml"
  : >"$SCCACHE_WRAP_CONF"
  "$wrapper" --stop-server >/dev/null 2>&1 || true
  "$wrapper" --start-server >/dev/null \
    || { echo "release: sccache --start-server failed on port $SCCACHE_SERVER_PORT" >&2; return 1; }
  sccache_wrapper=$wrapper
}

release_sccache_stop() {
  [ -n "$sccache_wrapper" ] || return 0
  "$sccache_wrapper" --show-stats 2>/dev/null \
    | grep -E 'Compile requests executed|Cache hits  |Cache misses  ' | sed 's/^/    sccache: /' || true
  "$sccache_wrapper" --stop-server >/dev/null 2>&1 || true
  sccache_wrapper=""
}
