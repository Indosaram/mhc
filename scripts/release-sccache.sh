# Sourced by release-linux.sh and release-macos.sh (release-windows.ps1 does the same inline).
#
# A release build gets its own sccache server on a private port. The shared server on the
# default port also serves interactive sessions, and it has died or hung mid-release: on
# Windows the build froze for an hour, on Linux every crate after the crash fell back to a
# slow local compile behind a timeout. A fresh server keeps the cache without that state.
# The cargo rustc-wrapper must leave SCCACHE_SERVER_PORT alone when it is already set.

release_sccache_wrapper() {
  if [ -n "${RUSTC_WRAPPER:-}" ]; then
    printf '%s' "$RUSTC_WRAPPER"
    return
  fi
  sed -n 's/^[[:space:]]*rustc-wrapper[[:space:]]*=[[:space:]]*"\(.*\)"[[:space:]]*$/\1/p' \
    "${CARGO_HOME:-$HOME/.cargo}/config.toml" 2>/dev/null | head -n 1
}

release_sccache_start() {
  sccache_wrapper=$(release_sccache_wrapper)
  case "$(basename "${sccache_wrapper:-none}")" in
    sccache*) ;;
    *) sccache_wrapper=""; return 0 ;;
  esac
  export SCCACHE_SERVER_PORT="${MHC_RELEASE_SCCACHE_PORT:-4237}"
  export SCCACHE_ERROR_LOG="${TMPDIR:-/tmp}/mhc-release-sccache.log"
  "$sccache_wrapper" --stop-server >/dev/null 2>&1 || true
  "$sccache_wrapper" --start-server >/dev/null \
    || { echo "release: sccache --start-server failed on port $SCCACHE_SERVER_PORT" >&2; return 1; }
}

release_sccache_stop() {
  [ -n "${sccache_wrapper:-}" ] || return 0
  "$sccache_wrapper" --show-stats 2>/dev/null \
    | grep -E 'Compile requests executed|Cache hits  |Cache misses  ' | sed 's/^/    sccache: /' || true
  "$sccache_wrapper" --stop-server >/dev/null 2>&1 || true
}
