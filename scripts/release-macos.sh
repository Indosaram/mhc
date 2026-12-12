#!/usr/bin/env bash
# Build the macOS release package locally on an Apple Silicon mac, like the CI macos-aarch64 job.
#
# Usage: scripts/release-macos.sh <version> <output-dir>
#   <version>     MHC_BUILD_VERSION, e.g. 2026.10.23
#   <output-dir>  receives mhc-macos-aarch64.tar.gz and mhc-macos-aarch64.tar.gz.sha256
# Needs: cargo, bun, node, git, protoc. Honors CARGO_TARGET_DIR. Never uploads anything.
# Output carries linker ad-hoc signatures unless MHC_MAC_SIGN_IDENTITY or MHC_MAC_SIGN_ENV
# is set, in which case scripts/release-macos-sign.sh signs and notarizes the archive.
set -euo pipefail

version="${1:?usage: release-macos.sh <version> <output-dir>}"
outdir="${2:?usage: release-macos.sh <version> <output-dir>}"
version="${version#v}"
test "$(uname -s)-$(uname -m)" = Darwin-arm64
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo"
mkdir -p "$outdir"
outdir="$(cd "$outdir" && pwd)"
target_dir="${CARGO_TARGET_DIR:-$repo/target}"
case "$target_dir" in /*) ;; *) target_dir="$repo/$target_dir" ;; esac
export CARGO_TARGET_DIR="$target_dir"
name=mhc-macos-aarch64
work="$(mktemp -d "${TMPDIR:-/tmp}/mhc-rel-XXXXXX")"
trap 'rm -rf "$work"' EXIT

omowright_commit() {
  local commit
  commit=$(bun -e 'console.log((await Bun.file("assets/omo-latest/manifest.json").json()).browserRuntime.dependency.commit)' 2>/dev/null | tr -d '\r\n ')
  if ! printf '%s' "$commit" | grep -Eq '^[0-9a-f]{40}$'; then
    echo "could not read browserRuntime.dependency.commit from assets/omo-latest/manifest.json (got '$commit')" >&2
    return 1
  fi
  printf '%s' "$commit"
}

commit=$(omowright_commit)

export MHC_BUILD_VERSION="$version"
# Release builds never go through a rustc wrapper: a shared sccache server has hung or failed
# whole release builds, and a release must not depend on that service being healthy.
unset RUSTC_WRAPPER CARGO_BUILD_RUSTC_WRAPPER
cargo build --release --locked --config "build.rustc-wrapper=''" \
  -p maho-cli -p maho-lsp -p maho-ast-grep -p maho-git-bash -p maho-senpi-desktop-engine --bins
rel="$target_dir/release"
test "$("$rel/mhc" --version | tr -d '\r')" = "$MHC_BUILD_VERSION"
test -f "$rel/mhc-launcher"

commit=$(omowright_commit)
git init -q "$work/omowright"
git -C "$work/omowright" fetch -q --depth 1 https://github.com/code-yeongyu/omowright.git "$commit"
git -C "$work/omowright" checkout -q FETCH_HEAD
(cd "$work/omowright" && bun install --frozen-lockfile --ignore-scripts --production)
node assets/omo-latest/stage-omowright-runtime.mjs --source "$work/omowright" --target "$work/omowright-runtime"

stage="$work/dist/$name"
mkdir -p "$work/dist"
bun tools/package-native.mjs --binary "$rel/mhc" --launcher-binary "$rel/mhc-launcher" --output "$stage" \
  --mhc-lsp-binary "$rel/mhc-lsp" --ast-grep-binary "$rel/mhc-ast-grep" --git-bash-binary "$rel/mhc-git-bash" --desktop-engine-binary "$rel/senpi-desktop-engine" \
  --omowright-runtime "$work/omowright-runtime"
test -x "$stage/senpi-desktop-engine"
test -x "$stage/mhc-launcher"
bun tools/package-native.mjs --verify-only "$stage"
"$stage/mhc" --version

scripts/package-archive.sh "$work/dist" "$name"
if [ -n "${MHC_MAC_SIGN_ENV:-}" ] || [ -n "${MHC_MAC_SIGN_IDENTITY:-}" ]; then
  (
    if [ -n "${MHC_MAC_SIGN_ENV:-}" ]; then
      [ -f "$MHC_MAC_SIGN_ENV" ] || { echo "release-macos: MHC_MAC_SIGN_ENV not found: $MHC_MAC_SIGN_ENV" >&2; exit 1; }
      set -a
      # shellcheck disable=SC1090,SC1091
      . "$MHC_MAC_SIGN_ENV"
      set +a
    fi
    bash "$repo/scripts/release-macos-sign.sh" "$work/dist/$name.tar.gz"
  )
fi
mv "$work/dist/$name.tar.gz" "$work/dist/$name.tar.gz.sha256" "$outdir/"
echo "wrote $outdir/$name.tar.gz"
