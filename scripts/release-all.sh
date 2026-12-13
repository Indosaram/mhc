#!/usr/bin/env bash
# Usage: scripts/release-all.sh <version> [--build-only]
#
# Builds the three release targets on their own hosts, then signs and publishes.
# MHC_RELEASE_RUN reuses an existing run directory and skips all three build stages,
# for finishing a run that stopped after the assets were produced.
# Host-specific failure modes live in docs/release.md, not here.
#
# Nothing host-specific is tracked: the ssh destinations, the remote base directories and
# the tool paths come from the environment, or from a file named by MHC_RELEASE_ENV. See
# "Configuration" in docs/release.md.
#
# Every target is built from one commit: this checkout supplies that commit and nothing
# else. Linux builds in a clean clone of it, the remote hosts fetch it and clean their
# checkout, and the omowright pin is read out of the commit instead of the working tree.
set -euo pipefail

version="${1:?usage: release-all.sh <version> [--build-only]}"
mode="${2:-}"
version="${version#v}"
reuse_run="${MHC_RELEASE_RUN:-}"
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo"

die() { echo "release-all: $*" >&2; exit 1; }
step() { echo; echo "=== $* ($(date +%H:%M:%S))"; }

# Quote for a POSIX shell (the mac host) and for PowerShell (the Windows host). The Windows
# login shell is not assumed to be PowerShell at all: see win_ps below.
# %q would be simpler but only bash's own sh mode reads it back the same way.
sh_quote() {
  local value=$1
  printf "'%s'" "${value//\'/\'\\\'\'}"
}
ps_quote() {
  local value=$1
  printf "'%s'" "${value//\'/\'\'}"
}

case "$mode" in
  "" | --build-only) ;;
  *) die "unknown mode '$mode' (expected --build-only)" ;;
esac
if [ -n "$reuse_run" ] && [ "$mode" = "--build-only" ]; then
  die "MHC_RELEASE_RUN cannot be combined with --build-only"
fi
# The version reaches remote shells and PowerShell string literals; keep it to characters
# that need no quoting anywhere.
printf '%s' "$version" | grep -Eq '^[0-9A-Za-z]+([._-][0-9A-Za-z]+)*$' \
  || die "unexpected version '$version'"

release_env="${MHC_RELEASE_ENV:-}"
if [ -n "$release_env" ]; then
  [ -f "$release_env" ] || die "MHC_RELEASE_ENV=$release_env does not exist"
  # shellcheck disable=SC1090,SC1091
  . "$release_env"
fi

win_host="${MHC_WIN_HOST:-}"
mac_host="${MHC_MAC_HOST:-}"
mac_sign_host="${MHC_MAC_SIGN_HOST:-}"
mac_sign_env="${MHC_MAC_SIGN_ENV:-}"
mac_proxy_port="${MHC_MAC_PROXY_PORT:-}"
proxy_pid=""
allow_unsigned_macos="${MHC_ALLOW_UNSIGNED_MACOS:-0}"
win_protoc="${MHC_WIN_PROTOC:-}"
win_base=""
mac_base=""
win_scratch=""
mac_sign_dir=""
cleanup_scratch() {
  [ -n "$proxy_pid" ] && kill "$proxy_pid" 2>/dev/null
  [ -n "$win_scratch" ] && rm -rf "$win_scratch"
  if [ -n "$mac_sign_dir" ] && [ -n "$mac_sign_host" ]; then
    ssh -o BatchMode=yes -o ConnectTimeout=8 "$mac_sign_host" "rm -rf $(sh_quote "$mac_sign_dir")" >/dev/null 2>&1 || true
  fi
}
trap cleanup_scratch EXIT
# The per-target scripts read this from the environment, so a bare assignment inside the
# sourced file would otherwise never reach them.
[ -n "$win_host" ] || die "set MHC_WIN_HOST (environment, or a file named by MHC_RELEASE_ENV): host names stay out of this repository"
[ -n "$mac_host" ] || die "set MHC_MAC_HOST (environment, or a file named by MHC_RELEASE_ENV): host names stay out of this repository"

# /tmp is a RAM-backed tmpfs on Linux hosts; a full tree copy plus bun install
# there consumes memory and dies as "Disk quota exceeded". Stage off the tmpfs.
export TMPDIR="${MHC_RELEASE_TMPDIR:-${TMPDIR:-/var/tmp}}"
mkdir -p "$TMPDIR"

linux_cache="${MHC_RELEASE_CACHE:-$HOME/.cache/mhc-release-build}"
mkdir -p "$linux_cache"
# The source checkouts and cargo caches below are shared by every release, on every host,
# so two concurrent runs would overwrite each other's trees mid-build.
exec 9>"$linux_cache/release.lock"
flock -n 9 || die "another release-all.sh run holds $linux_cache/release.lock"

release_target="${MHC_RELEASE_TARGET_DIR:-$linux_cache/target}"
case "$release_target" in
  /*) ;;
  *) release_target="$repo/$release_target" ;;
esac
export CARGO_TARGET_DIR="$release_target"

# MHC_RELEASE_OUT names the *parent* of this run's directory. Only the directory this
# script creates is ever deleted, so a pre-existing output directory keeps everything
# that was in it before the release.
out_base="${MHC_RELEASE_OUT:-$HOME/.cache/mhc-release}"
mkdir -p "$out_base"
out_base="$(cd "$out_base" && pwd)"
if [ -n "$reuse_run" ]; then
  [ -d "$reuse_run" ] || die "MHC_RELEASE_RUN=$reuse_run does not exist"
  case "$reuse_run" in
    "$out_base"/*) out_run="$(cd "$reuse_run" && pwd)" ;;
    *) die "refusing to reuse $reuse_run: it is not inside $out_base" ;;
  esac
  echo "    reusing $out_run (build stages skipped)"
else
  out_run="$(mktemp -d "$out_base/$version-XXXXXXXX")"
fi
run_name="rel-${out_run##*/}"
# Each platform builds from one checkout path reused by every release. Cargo keys a
# workspace crate's artifacts by its absolute path, so a fresh path per run recompiled
# every workspace crate even with the cargo cache warm. The checkouts are reset to the
# release commit and `git clean -qdf`-ed before each build.
linux_src="$linux_cache/src"
unix_dir="$out_run/unix"
win_dir="$out_run/windows"
mac_archive="$unix_dir/mhc-macos-aarch64.tar.gz"
mac_signed_marker="$out_run/.macos-signed.sha256"
mkdir -p "$unix_dir" "$win_dir"

mac_archive_is_signed() {
  [ -f "$mac_archive" ] && [ -f "$mac_signed_marker" ] || return 1
  local want got
  want=$(tr -d '\r\n' < "$mac_signed_marker" 2>/dev/null || true)
  got=$(sha256sum "$mac_archive" | awk '{print $1}')
  [ -n "$want" ] && [ "$want" = "$got" ]
}

mac_sign_env_cmd() {
  local cmd=""
  if [ -n "$mac_sign_env" ]; then
    cmd="[ -f $(sh_quote "$mac_sign_env") ] || { echo $(sh_quote "release-all: MHC_MAC_SIGN_ENV not found on $mac_sign_host: $mac_sign_env") >&2; exit 1; }; set -a; . $(sh_quote "$mac_sign_env"); set +a; "
  fi
  local var val
  for var in \
    MHC_MAC_SIGN_IDENTITY \
    MHC_MAC_SIGN_TEAM_ID \
    MHC_MAC_NOTARY_PROFILE \
    MHC_MAC_NOTARY_KEY \
    MHC_MAC_NOTARY_KEY_ID \
    MHC_MAC_NOTARY_ISSUER \
    MHC_MAC_KEYCHAIN \
    MHC_MAC_KEYCHAIN_PASSWORD_FILE; do
    val="${!var:-}"
    if [ -n "$val" ]; then
      cmd="${cmd}export ${var}=$(sh_quote "$val"); "
    fi
  done
  printf '%s' "$cmd"
}

stage_mac_signer() {
  local mac_sign_base="${MHC_MAC_SIGN_BASE:-}"
  if [ -z "$mac_sign_base" ]; then
    local mac_sign_home
    mac_sign_home=$(ssh -o BatchMode=yes "$mac_sign_host" 'printf %s "$HOME"' | tr -d '\r') \
      || die "could not resolve home on $mac_sign_host"
    mac_sign_base="$mac_sign_home/build"
  fi
  mac_sign_base=$(printf '%s' "$mac_sign_base" | sed 's#/*$##')
  mac_sign_dir="$mac_sign_base/$run_name-sign"
  git archive "$release_commit" \
    scripts/release-macos-sign.sh \
    scripts/package-archive.sh \
    tools/package-native.mjs \
    | ssh -o BatchMode=yes "$mac_sign_host" \
        "dir=$(sh_quote "$mac_sign_dir") && rm -rf \"\$dir\" && mkdir -p \"\$dir\" && tar -xf - -C \"\$dir\"" \
    || die "could not stage macOS signing scripts on $mac_sign_host"
}

# The commit tag "$tag" points at on origin, or empty when the tag does not exist yet.
# `git ls-remote` is used instead of `gh` so a missing login cannot be mistaken for a
# missing tag; a failed lookup is fatal. Annotated tags list a peeled `^{}` ref, which is
# the commit, so prefer it over the tag object's own sha.
remote_tag_commit() {
  local refs peeled
  refs=$(git ls-remote --tags origin "refs/tags/$tag" "refs/tags/$tag^{}") || return 1
  [ -n "$refs" ] || return 0
  peeled=$(printf '%s\n' "$refs" | awk -v want="refs/tags/$tag^{}" '$2 == want { print $1 }')
  if [ -n "$peeled" ]; then
    printf '%s' "$peeled"
  else
    printf '%s\n' "$refs" | awk -v want="refs/tags/$tag" '$2 == want { print $1 }'
  fi
}

step "preflight"
[ "$(git rev-parse --abbrev-ref HEAD)" = "main" ] || die "release from main"
git fetch -q origin main
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] || die "HEAD is not pushed to origin/main"
release_commit=$(git rev-parse HEAD)
version_commit=$(git rev-parse --short "$release_commit")
tag="v$version"
echo "    v$version from $version_commit"
if [ -n "$(git status --porcelain)" ]; then
  echo "    note: this checkout has uncommitted work; every target is built from $version_commit, not from it"
fi

if [ "$mode" = "--build-only" ]; then
  echo "    build-only: no tag is queried, created or checked"
else
  existing_tag=$(remote_tag_commit) || die "could not read refs/tags/$tag from origin"
  if [ -n "$existing_tag" ]; then
    [ "$existing_tag" = "$release_commit" ] \
      || die "tag $tag already points at ${existing_tag:0:12}, not $version_commit; use the next version"
    echo "    tag $tag already at $version_commit"
  else
    echo "    tag $tag will be created at $release_commit"
  fi
fi

omowright_commit=$(git show "$release_commit:assets/omo-latest/manifest.json" \
  | node -e 'let s="";process.stdin.setEncoding("utf8");process.stdin.on("data",d=>s+=d).on("end",()=>process.stdout.write(String(JSON.parse(s).browserRuntime.dependency.commit||"")))') \
  || die "could not read assets/omo-latest/manifest.json at $version_commit"
printf '%s' "$omowright_commit" | grep -Eq '^[0-9a-f]{40}$' \
  || die "assets/omo-latest/manifest.json at $version_commit has no browserRuntime.dependency.commit"
echo "    omowright $omowright_commit"

need_mac_sign=1
if [ "$allow_unsigned_macos" = "1" ]; then
  [ "$mode" = "--build-only" ] \
    || die "MHC_ALLOW_UNSIGNED_MACOS=1 is only allowed with --build-only; published releases must be signed and notarized"
  need_mac_sign=0
  echo "    warning: skipping macOS Developer ID signing and notarization (MHC_ALLOW_UNSIGNED_MACOS=1)"
elif mac_archive_is_signed; then
  need_mac_sign=0
  echo "    macos-aarch64 already signed and notarized in $out_run (sha256 verified)"
else
  [ -n "$mac_sign_host" ] \
    || die "set MHC_MAC_SIGN_HOST (environment, or a file named by MHC_RELEASE_ENV): macOS releases must be signed and notarized"
  ssh -o BatchMode=yes -o ConnectTimeout=8 "$mac_sign_host" true 2>/dev/null \
    || die "macOS signing host $mac_sign_host is unreachable over ssh"
  stage_mac_signer
  ssh -o BatchMode=yes "$mac_sign_host" \
    "$(mac_sign_env_cmd)bash $(sh_quote "$mac_sign_dir/scripts/release-macos-sign.sh") --preflight" \
    || die "macOS signing preflight failed on $mac_sign_host"
fi

if [ -n "$reuse_run" ]; then
  for asset in "$unix_dir"/*.tar.gz "$unix_dir"/*.sha256 "$win_dir"/*.zip "$win_dir"/*.sha256; do
    [ -e "$asset" ] || die "reuse run is missing $asset"
  done
  echo
  echo "=== build stages skipped (MHC_RELEASE_RUN)"
else

step "linux-x86_64 (local)"
[ -d "$linux_src/.git" ] || git init -q "$linux_src"
git -C "$linux_src" fetch -q --depth 1 "$repo" "$release_commit"
git -C "$linux_src" checkout -q --force --detach FETCH_HEAD
git -C "$linux_src" clean -qdf
[ "$(git -C "$linux_src" rev-parse HEAD)" = "$release_commit" ] \
  || die "the clean checkout is not on $version_commit"
bash "$linux_src/scripts/release-linux.sh" "$version" "$unix_dir"

step "windows-x86_64 ($win_host)"
# The remote login shell is not ours to choose: a Windows ssh account may land in cmd.exe,
# in Windows PowerShell 5.1, or in pwsh, and `$env:USERPROFILE` only means anything in the
# last two. Every command below therefore travels as a PowerShell -EncodedCommand, which is
# base64 UTF-16LE and cannot be reinterpreted by whichever shell the account starts in.
# `-File` on a bare `pwsh` had the same defect: cmd.exe passes it through, but the argument
# quoting only holds when the login shell already parses like POSIX sh.
win_ps() { # win_ps <script-file> -> runs it on the Windows host, returns its stdout
  local encoded
  encoded=$(iconv -f UTF-8 -t UTF-16LE <"$1" | base64 -w0) \
    || die "could not encode $1 for $win_host"
  ssh -o BatchMode=yes "$win_host" \
    "powershell -NoProfile -ExecutionPolicy Bypass -EncodedCommand $encoded"
}
win_scratch="$(mktemp -d)"

win_base="${MHC_WIN_BASE:-}"
if [ -z "$win_base" ]; then
  printf '%s\n' 'Write-Output $env:USERPROFILE' >"$win_scratch/profile.ps1"
  win_base=$(win_ps "$win_scratch/profile.ps1" | tr -d '\r' | grep -E '^[A-Za-z]:' | head -n 1) \
    || die "could not resolve USERPROFILE on $win_host"
  [ -n "$win_base" ] || die "could not resolve USERPROFILE on $win_host"
  win_base="$win_base/build"
fi
win_base=$(printf '%s' "$win_base" | tr '\\' '/' | sed 's#/*$##')
win_src="$win_base/mhc-release-src"
win_out="$win_base/$run_name/out"

# One cargo cache for every Windows release, outside the checkout so `git clean` and a
# re-created checkout leave it alone. The version check in release-windows.ps1 still fails loudly if this
# cache ever feeds back a binary built for another version.
win_target="${MHC_WIN_TARGET_DIR:-$win_base/mhc-release-target}"
win_target=$(printf '%s' "$win_target" | tr '\\' '/' | sed 's#/*$##')

# Continue plus explicit $LASTEXITCODE checks: PowerShell treats a native command's stderr
# output as fatal under Stop (release-windows.ps1 says the same). `clean -qdf` keeps ignored
# files (build output worth staying warm) and removes untracked ones, which are exactly the
# stale source a reused checkout could otherwise ship.
win_prepare="$win_scratch/prepare.ps1"
printf '%s\n' \
  "\$ErrorActionPreference = 'Continue'" \
  "\$src = $(ps_quote "$win_src")" \
  "if (-not (Test-Path (Join-Path \$src '.git'))) {" \
  "  New-Item -ItemType Directory -Force -Path \$src | Out-Null" \
  "  git init -q \$src" \
  "  if (\$LASTEXITCODE -ne 0) { exit 1 }" \
  "  git -C \$src remote add origin https://github.com/Indosaram/mhc.git" \
  "  if (\$LASTEXITCODE -ne 0) { exit 1 }" \
  "}" \
  "git -C \$src fetch -q --depth 1 origin $release_commit" \
  "if (\$LASTEXITCODE -ne 0) { exit 1 }" \
  "git -C \$src checkout -q --force FETCH_HEAD" \
  "if (\$LASTEXITCODE -ne 0) { exit 1 }" \
  "git -C \$src clean -qdf" \
  "if (\$LASTEXITCODE -ne 0) { exit 1 }" \
  "exit 0" >"$win_prepare"
win_ps "$win_prepare" >/dev/null || die "could not prepare $win_src on $win_host"

printf '%s\n' "git -C $(ps_quote "$win_src") rev-parse HEAD" >"$win_scratch/head.ps1"
win_ps "$win_scratch/head.ps1" | tr -d '\r' | grep -qx "$release_commit" \
  || die "$win_host is not on $version_commit"

# The build runs through the same channel, so its arguments never pass through a foreign
# shell. The script is launched with `&` in this process so its own
# `$ErrorActionPreference = "Continue"` applies exactly as it does when run by hand, and the
# explicit `exit $LASTEXITCODE` carries its status back to ssh. LASTEXITCODE is zeroed first
# so a script that returns without setting it cannot inherit a stale status.
protoc_arg=""
[ -n "$win_protoc" ] && protoc_arg=" -ProtocPath $(ps_quote "$win_protoc")"
printf '%s\n' \
  "\$global:LASTEXITCODE = 0" \
  "\$env:CARGO_TARGET_DIR = $(ps_quote "$win_target")" \
  "& $(ps_quote "$win_src/scripts/release-windows.ps1") -Version $(ps_quote "$version") -OutputDir $(ps_quote "$win_out") -OmowrightCommit $(ps_quote "$omowright_commit")${protoc_arg}" \
  "exit \$LASTEXITCODE" >"$win_scratch/build.ps1"
win_ps "$win_scratch/build.ps1" || die "windows build failed"
# scp hands the remote path to that host as given, so it cannot carry quoting or spaces; the
# base directories are documented as space-free for this reason.
scp -o BatchMode=yes "$win_host:$win_out/*" "$win_dir/" || die "could not collect windows assets"

step "macos-aarch64 ($mac_host)"
# A mac builder without direct internet reaches GitHub, npm and crates.io through an HTTP
# CONNECT proxy that runs here and is forwarded to it over the same ssh connection (-R).
# Plain ssh -R SOCKS is not enough: bun refuses SOCKS proxies (UnsupportedProxyProtocol).
mac_ssh=(ssh -o BatchMode=yes)
mac_proxy=""
if [ -n "$mac_proxy_port" ]; then
  printf '%s' "$mac_proxy_port" | grep -Eq '^[0-9]+$' || die "MHC_MAC_PROXY_PORT must be a port number"
  coproc PROXY { exec bun "$repo/scripts/release-http-proxy.mjs" "$mac_proxy_port" 2>&1; }
  proxy_pid=$PROXY_PID
  read -r -t 15 proxy_ready <&"${PROXY[0]}" || true
  [ "${proxy_ready:-}" = "listening $mac_proxy_port" ] \
    || die "release-http-proxy did not start on 127.0.0.1:$mac_proxy_port: ${proxy_ready:-no output}"
  mac_ssh=(ssh -o BatchMode=yes -o ExitOnForwardFailure=yes -R "127.0.0.1:$mac_proxy_port:127.0.0.1:$mac_proxy_port")
  p="http://127.0.0.1:$mac_proxy_port"
  mac_proxy="export HTTPS_PROXY=$p HTTP_PROXY=$p https_proxy=$p http_proxy=$p; "
fi
# Run one command on the mac builder and fail unless it reports exit 0. The ssh exit status
# alone cannot be trusted there: that host runs commands through /usr/bin/login, which
# returns 0 for every command, so a failed build used to surface only at the scp step.
mac_run() {
  local log="$out_run/mac-ssh.log" status
  "${mac_ssh[@]}" "$mac_host" "$mac_proxy$1"'
printf "\n__mhc_exit=%s\n" "$?"' 2>&1 | tee "$log" | grep -v '^__mhc_exit='
  status=$(sed -n 's/^__mhc_exit=\([0-9][0-9]*\)$/\1/p' "$log" | tail -n 1)
  [ "$status" = 0 ]
}
if ssh -o BatchMode=yes -o ConnectTimeout=8 "$mac_host" true 2>/dev/null; then
  mac_base="${MHC_MAC_BASE:-}"
  if [ -z "$mac_base" ]; then
    mac_home=$(ssh -o BatchMode=yes "$mac_host" 'printf %s "$HOME"' | tr -d '\r') \
      || die "could not resolve home on $mac_host"
    mac_base="$mac_home/build"
  fi
  mac_base=$(printf '%s' "$mac_base" | sed 's#/*$##')
  mac_src="$mac_base/mhc-release-src"
  mac_out="$mac_base/$run_name/out"
  # One cargo cache for every mac release, as on Windows. release-macos.sh already honors this variable
  # and re-checks the built binary's version, so a stale cache cannot ship silently.
  mac_target="${MHC_MAC_TARGET_DIR:-$mac_base/mhc-release-target}"
  mac_target=$(printf '%s' "$mac_target" | sed 's#/*$##')
  mac_prepare=$(printf '%s\n' \
    "src=$(sh_quote "$mac_src")" \
    "if [ -d \"\$src/.git\" ]; then" \
    "  git -C \"\$src\" fetch -q --depth 1 origin $release_commit || exit 1" \
    "  git -C \"\$src\" checkout -q --force FETCH_HEAD || exit 1" \
    "else" \
    "  mkdir -p \"\$src\" || exit 1" \
    "  git init -q \"\$src\" || exit 1" \
    "  git -C \"\$src\" remote add origin https://github.com/Indosaram/mhc.git || exit 1" \
    "  git -C \"\$src\" fetch -q --depth 1 origin $release_commit || exit 1" \
    "  git -C \"\$src\" checkout -q --force FETCH_HEAD || exit 1" \
    "fi" \
    "git -C \"\$src\" clean -qdf")
  mac_run "$mac_prepare" || die "could not prepare $mac_src on $mac_host"
  ssh -o BatchMode=yes "$mac_host" "git -C $(sh_quote "$mac_src") rev-parse HEAD" | tr -d '\r' | grep -qx "$release_commit" \
    || die "$mac_host is not on $version_commit"
  mac_build="export CARGO_TARGET_DIR=$(sh_quote "$mac_target"); cd $(sh_quote "$mac_src") &&"
  mac_build="$mac_build bash scripts/release-macos.sh $(sh_quote "$version") $(sh_quote "$mac_out")"
  mac_run "$mac_build" || die "macos build failed"
  scp -o BatchMode=yes "$mac_host:$mac_out/*" "$unix_dir/" || die "could not collect macos assets"
else
  die "$mac_host is unreachable over ssh; host details and routing live in the private build-host note AGENTS.md names (docs/release.md)"
fi

fi # end of build stages

if [ "$need_mac_sign" -eq 1 ]; then
  step "macos-aarch64 sign & notarize ($mac_sign_host)"
  [ -f "$mac_archive" ] || die "missing build asset: $mac_archive"
  remote_archive="$mac_sign_dir/mhc-macos-aarch64.tar.gz"
  scp -o BatchMode=yes "$mac_archive" "$mac_sign_host:$remote_archive" \
    || die "could not upload macos archive to $mac_sign_host"
  ssh -o BatchMode=yes "$mac_sign_host" \
    "$(mac_sign_env_cmd)bash $(sh_quote "$mac_sign_dir/scripts/release-macos-sign.sh") $(sh_quote "$remote_archive")" \
    || die "macos signing/notarization failed on $mac_sign_host"
  scp -o BatchMode=yes "$mac_sign_host:$remote_archive" "$mac_archive.signed" \
    || die "could not download signed macos archive from $mac_sign_host"
  scp -o BatchMode=yes "$mac_sign_host:$remote_archive.sha256" "$mac_archive.signed.sha256" \
    || die "could not download signed macos checksum from $mac_sign_host"
  expected_mac_sha=$(awk '{print $1}' "$mac_archive.signed.sha256")
  actual_mac_sha=$(sha256sum "$mac_archive.signed" | awk '{print $1}')
  [ -n "$expected_mac_sha" ] && [ "$expected_mac_sha" = "$actual_mac_sha" ] \
    || die "signed macos archive checksum mismatch after download"
  mv -f "$mac_archive.signed" "$mac_archive"
  rm -f "$mac_archive.signed.sha256" "$mac_archive.minisig"
  printf '%s\n' "$actual_mac_sha" > "$mac_signed_marker"
fi

step "checksums"
for reuse_asset in "$unix_dir"/*.tar.gz "$win_dir"/*.zip; do
  [ -e "$reuse_asset" ] || die "missing build asset: $reuse_asset"
done
for f in "$unix_dir"/*.tar.gz "$win_dir"/*.zip; do
  [ -e "$f" ] || continue
  (cd "$(dirname "$f")" && sha256sum "$(basename "$f")" > "$(basename "$f").sha256")
done

if [ "$mode" = "--build-only" ]; then
  echo
  echo "build-only: assets in $out_run; the Linux checkout is at $linux_src"
  find "$out_run" \( -name '*.tar.gz' -o -name '*.zip' \) -printf '%f  %s bytes\n' | sort
  exit 0
fi

step "sign"
key="${MHC_RELEASE_KEY:-$HOME/.config/mhc-release/mhc-release.key}"
password_file="${MHC_RELEASE_PASSWORD_FILE:-$HOME/.config/mhc-release/password}"
[ -f "$key" ] || die "release key not found: $key"
# minisign 0.12 reads an encrypted key's password from the terminal only. Feeding the
# owner's password file on stdin makes signing non-interactive without touching the key.
sign_one() {
  local f=$1
  if [ -f "$password_file" ]; then
    cat "$password_file" | minisign -S -s "$key" -m "$f" -x "$f.minisig" \
      || die "signing failed: $f"
  else
    minisign -S -s "$key" -m "$f" -x "$f.minisig" || die "signing failed: $f"
  fi
  minisign -V -p "${MHC_RELEASE_PUBKEY:-$HOME/.config/mhc-release/mhc-release.pub}" \
    -m "$f" -x "$f.minisig" -q || die "signature verification failed: $f"
}
for f in "$unix_dir"/*.tar.gz "$win_dir"/*.zip; do
  [ -e "$f" ] || continue
  sign_one "$f"
done
cp "${MHC_RELEASE_PUBKEY:-$HOME/.config/mhc-release/mhc-release.pub}" "$out_run/mhc-release.pub" 2>/dev/null || true

step "publish"
# Re-read the tag now: another run could have created it during the build, and --target
# would then fail late or, worse, a moved tag would ship assets for other sources.
published_before=$(remote_tag_commit) || die "could not read refs/tags/$tag from origin"
if [ -n "$published_before" ]; then
  [ "$published_before" = "$release_commit" ] \
    || die "tag $tag points at ${published_before:0:12}, not $version_commit"
  tag_args=(--verify-tag)
else
  tag_args=(--target "$release_commit")
fi
gh release create "$tag" "${tag_args[@]}" --repo Indosaram/mhc --title "mhc $tag" --draft \
  "$unix_dir"/*.tar.gz "$unix_dir"/*.sha256 "$unix_dir"/*.minisig \
  "$win_dir"/*.zip "$win_dir"/*.sha256 "$win_dir"/*.minisig \
  "$out_run/mhc-release.pub" \
  || die "draft release creation failed"
gh release edit "$tag" --repo Indosaram/mhc --draft=false || die "publish failed"
published_after=$(remote_tag_commit) || die "could not read refs/tags/$tag from origin after publishing"
[ "$published_after" = "$release_commit" ] \
  || die "tag $tag does not point at $version_commit after publishing"
gh release view "$tag" --repo Indosaram/mhc --json tagName,assets -q '.tagName, (.assets[].name)'

step "cleanup"
if [ -n "$reuse_run" ]; then
  echo "    kept $out_run (reuse run; delete after verifying the release)"
else
  case "$out_run" in
    "$out_base"/*) rm -rf "$out_run" ;;
    *) die "refusing to remove $out_run: it is not inside $out_base" ;;
  esac
fi
if [ -n "$win_base" ]; then
  win_cleanup="$win_scratch/cleanup.ps1"
  printf '%s\n' \
    "\$target = $(ps_quote "$win_base/$run_name")" \
    "if (Test-Path \$target) { Remove-Item -Recurse -Force \$target }" \
    "exit 0" >"$win_cleanup"
  win_ps "$win_cleanup" >/dev/null 2>&1 || true
fi
if [ -n "$mac_base" ]; then
  ssh -o BatchMode=yes "$mac_host" "rm -rf $(sh_quote "$mac_base/$run_name")" 2>/dev/null || true
fi
echo "done"
