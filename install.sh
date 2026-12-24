#!/bin/sh
# Install mhc from a GitHub Release.
#
#   curl -fsSL https://raw.githubusercontent.com/Indosaram/mhc/main/install.sh | sh
#
# Layout (install root R = MHC_INSTALL_DIR):
#   R/mhc                  stable launcher; the bin symlink points here, and it is replaced only when
#                          the installed package carries a different one
#   R/current.json         {"schemaVersion":1,"current":"<v>","previous":"<v>"|null}
#   R/versions/<v>/        one complete release package (payload mhc, siblings, skills, manifest.json)
#   R/versions/<v>.lock    held shared by running sessions of that version
# A flat install from an older release (R/mhc + R/manifest.json, no versions/) is migrated into
# R/versions/<old>/ and kept as `previous`. Running the installer again repairs a damaged install.
#
# Environment:
#   MHC_VERSION      release tag to install (default: latest), e.g. v2026.10.19
#   MHC_INSTALL_DIR  install root (default: ~/.local/share/mhc)
#   MHC_BIN_DIR      where the `mhc` symlink is created (default: ~/.local/bin)
#   MHC_PACKAGE_DIR  install an already extracted release package directory instead of downloading one
#   MHC_INSTALL_BASE_URL  download assets from this URL instead of the GitHub release (testing)
#   MHC_ALLOW_UNSIGNED=1  allow a release older than the first signed version that has no .minisig
#   MHC_VERIFY_ATTESTATION=1  also run `gh attestation verify` when gh is installed
set -eu
# Packages, locks and the pointer must be readable by every user of a shared install.
umask 022

repo="Indosaram/mhc"
# Trusted release signing key (same value as mhc-release.pub); never fetched from the release.
MHC_RELEASE_PUBKEY='RWR4GANxRiLz3QbBlgDTEW7J++qZ1fVmYPhYEN7cAnSsW4IJJ/smaLju'
# Releases from this version on must carry a .minisig.
first_signed_version="2026.10.24.1"
version="${MHC_VERSION:-latest}"
install_dir="${MHC_INSTALL_DIR:-$HOME/.local/share/mhc}"
bin_dir="${MHC_BIN_DIR:-$HOME/.local/bin}"

say() { printf '%s\n' "$*"; }
die() { printf 'mhc install: %s\n' "$*" >&2; exit 1; }
no_prebuilt() {
  die "no prebuilt mhc for $(uname -s) $(uname -m); build from source: https://github.com/$repo#build-from-source"
}

case "$(uname -s)/$(uname -m)" in
  Linux/x86_64 | Linux/amd64) target="linux-x86_64" ;;
  Darwin/arm64 | Darwin/aarch64) target="macos-aarch64" ;;
  Darwin/x86_64)
    # A shell running under Rosetta on Apple silicon also reports x86_64.
    [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ] || no_prebuilt
    target="macos-aarch64"
    ;;
  *) no_prebuilt ;;
esac

pkg_name="mhc-$target"

if [ -z "${MHC_PACKAGE_DIR:-}" ]; then
  command -v curl >/dev/null || die "curl is required"
  command -v tar >/dev/null || die "tar is required"
  if command -v sha256sum >/dev/null; then
    sha256() { sha256sum "$1" | cut -d' ' -f1; }
  elif command -v shasum >/dev/null; then
    sha256() { shasum -a 256 "$1" | cut -d' ' -f1; }
  else
    die "sha256sum or shasum is required"
  fi
fi

# A release version is the string `mhc --version` prints, without a leading v; it becomes a directory name.
valid_version() {
  case "$1" in
    "" | .* | *[!A-Za-z0-9._+-]*) return 1 ;;
  esac
  [ "${#1}" -le 128 ]
}
# Prints the version; the binary's stdout, stderr and exit status are kept under $work for probe_report.
payload_version() {
  echo 0 >"$work/probe.status"
  "$1" --version >"$work/probe.out" 2>"$work/probe.err" || echo "$?" >"$work/probe.status"
  tr -d '\r' <"$work/probe.out" | head -n 1 | sed 's/^[vV]//'
}
# Why the last probe failed: exit status, first stderr lines, and a hint for a too-old system glibc.
probe_report() {
  printf ' (exit status %s)' "$(cat "$work/probe.status")"
  if [ -s "$work/probe.err" ]; then
    printf '\n'
    head -n 5 "$work/probe.err" | tr -d '\r' | sed 's/^/  /'
    if grep -q 'GLIBC_' "$work/probe.err"; then
      printf 'This mhc build needs a newer glibc than this system provides; please report it at https://github.com/Indosaram/mhc/issues'
    fi
  fi
}
pointer_field() {
  sed -n "s/.*\"$2\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p" "$1" | head -n 1
}
# Reads pointer file $1 into old_current and old_previous; false when mhc could not use it either.
read_pointer() {
  compact=$(tr -d '[:space:]' <"$1")
  case "$compact" in "{"*"}") ;; *) return 1 ;; esac
  case "$compact" in *'"schemaVersion":1'[!0-9.]*) ;; *) return 1 ;; esac
  old_current=$(pointer_field "$1" current)
  old_previous=$(pointer_field "$1" previous)
  valid_version "$old_current" && { [ -z "$old_previous" ] || valid_version "$old_previous"; }
}

# Takes an exclusive flock on stdin without waiting; it belongs to the open file, so the caller's descriptor
# keeps it. Returns 1 when it is held elsewhere and 2 when it cannot be taken here. macOS has perl but no flock(1).
try_lock() {
  if command -v flock >/dev/null; then
    flock -n 0
  elif command -v perl >/dev/null; then
    perl -MFcntl=:flock -e 'flock(STDIN, LOCK_EX | LOCK_NB) or exit($!{EWOULDBLOCK} ? 1 : 2)'
  else
    return 2
  fi
}
# Locks stdin, or stops with message $1 when another process holds it.
lock_or_die() {
  lock_status=0
  try_lock || lock_status=$?
  case "$lock_status" in
    0) ;;
    1) die "$1" ;;
    *) printf 'Warning: cannot lock %s; do not run another mhc install or update now.\n' "$install_dir" >&2 ;;
  esac
}

# True when every file of package $1 is present, identical and equally executable in $2. Files that only $2
# has (caches written by its scripts) do not matter.
same_package() {
  (
    cd "$1" && find . -type f -exec sh -c '
      installed="$1"
      shift
      for file; do
        cmp -s "$file" "$installed/$file" || exit 1
        [ ! -x "$file" ] || [ -x "$installed/$file" ] || exit 1
      done' sh "$2" {} +
  )
}
# A cut-off or blanked JSON object has no matching closing brace.
complete_json() {
  opened=$(($(tr -cd '{' <"$1" | wc -c)))
  closed=$(($(tr -cd '}' <"$1" | wc -c)))
  [ "$opened" -gt 0 ] && [ "$opened" -eq "$closed" ]
}
# Whether installed package $1, already known to differ from the staged $pkg, is damaged rather than another
# healthy build of the same version.
is_damaged() {
  [ -d "$1" ] && [ -f "$1/manifest.json" ] || return 0
  ! cmp -s "$1/manifest.json" "$pkg/manifest.json" || return 0
  complete_json "$1/manifest.json" || return 0
  [ "$(payload_version "$1/mhc")" != "$new" ]
}

# True when dotted numeric version $1 is >= $2; false when either is not purely numeric dotted.
version_ge() {
  case "$1$2" in *[!0-9.]* | "") return 1 ;; esac
  a="$1"
  b="$2"
  while [ -n "$a$b" ]; do
    ah="${a%%.*}"
    bh="${b%%.*}"
    [ -n "$ah" ] || ah=0
    [ -n "$bh" ] || bh=0
    [ "$ah" -gt "$bh" ] && return 0
    [ "$ah" -lt "$bh" ] && return 1
    case "$a" in *.*) a="${a#*.}" ;; *) a="" ;; esac
    case "$b" in *.*) b="${b#*.}" ;; *) b="" ;; esac
  done
  return 0
}
# Verifies $work/$asset against the pinned key. The release-hosted key is never used.
verify_signature() {
  tag="$version"
  if [ "$tag" = latest ]; then
    tag=""
    case "$final_url" in
      */releases/download/*/"$asset") tag="${final_url%/*}"; tag="${tag##*/}" ;;
    esac
  fi
  if ! curl -fsSL -o "$work/$asset.minisig" "$base/$asset.minisig" 2>/dev/null; then
    rm -f "$work/$asset.minisig"
    # An unresolvable tag is treated as current, i.e. signature required.
    if [ -z "$tag" ] || version_ge "${tag#v}" "$first_signed_version"; then
      die "release ${tag:-latest} has no signature ($asset.minisig); refusing to install"
    fi
    [ "${MHC_ALLOW_UNSIGNED:-}" = 1 ] || die "release $tag is unsigned; set MHC_ALLOW_UNSIGNED=1 to install it anyway"
    say "Warning: $tag is unsigned; installing because MHC_ALLOW_UNSIGNED=1 (sha256 verified)."
    return 0
  fi
  if command -v minisign >/dev/null; then
    minisign -Vm "$work/$asset" -P "$MHC_RELEASE_PUBKEY" >/dev/null || die "signature verification failed for $asset"
    say "Signature verified."
  else
    say "minisign not found; skipped signature check (sha256 verified). Install minisign for full verification."
  fi
  if [ "${MHC_VERIFY_ATTESTATION:-}" = 1 ] && command -v gh >/dev/null; then
    gh attestation verify "$work/$asset" --repo "$repo" || die "attestation verification failed for $asset"
  fi
}

asset="$pkg_name.tar.gz"
if [ -n "${MHC_INSTALL_BASE_URL:-}" ]; then
  base="${MHC_INSTALL_BASE_URL%/}"
elif [ "$version" = latest ]; then
  base="https://github.com/$repo/releases/latest/download"
else
  base="https://github.com/$repo/releases/download/$version"
fi
local_package="${MHC_PACKAGE_DIR:-}"
[ -z "$local_package" ] || [ -d "$local_package" ] || die "MHC_PACKAGE_DIR is not a directory: $local_package"

mkdir -p "$install_dir" "$bin_dir"
install_dir=$(cd "$install_dir" && pwd -P)

# Serialize with a running `mhc update` (same flock the updater takes). The lock comes before the work
# directory, so whoever holds it may remove a leftover .install.*.
exec 9>"$install_dir/.update.lock"
lock_or_die "another mhc update or install is running" <&9

work=$(mktemp -d "$install_dir/.install.XXXXXX")
damaged=""       # a damaged package moved out of the way
switching=0      # 1 while the root is between the old and the new version
migrating=""     # version of the flat install being moved into versions/
new_launcher=""  # "replaced" or "created" once the root launcher is being switched, its backup complete

# Puts the previous launcher, flat install and pointer back.
rollback() {
  case "$new_launcher" in
    replaced) mv -f "$work/launcher.old" "$install_dir/mhc" ;;
    created) rm -f "$install_dir/mhc" ;;
  esac
  if [ -n "$migrating" ]; then
    # Reverse order of the migration, so that a kill here can be continued as well.
    for entry in "$install_dir/versions/$migrating/manifest.json" "$install_dir/versions/$migrating/mhc" \
      "$install_dir/versions/$migrating"/*; do
      [ -e "$entry" ] || [ -L "$entry" ] || continue
      mv "$entry" "$install_dir/${entry##*/}"
    done
    rmdir "$install_dir/versions/$migrating"
  fi
  if [ "$had_pointer" = 1 ]; then
    mv -f "$work/current.json.old" "$install_dir/current.json"
  else
    rm -f "$install_dir/current.json"
  fi
}
finish() {
  finish_status=$?
  set +e
  trap '' HUP INT TERM
  if [ -n "$damaged" ] && [ ! -e "$dest" ]; then mv "$damaged" "$dest"; fi
  [ "$switching" = 0 ] || rollback
  rm -rf "$work"
  exit "$finish_status"
}
trap finish EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

pkg="$work/$pkg_name"
if [ -n "$local_package" ]; then
  cp -R "$local_package" "$pkg"
else
  say "Downloading $asset ($version)..."
  final_url=$(curl -fSL --progress-bar -o "$work/$asset" -w '%{url_effective}' "$base/$asset") || die "download failed: $base/$asset"
  curl -fsSL -o "$work/$asset.sha256" "$base/$asset.sha256" || die "download failed: $base/$asset.sha256"
  expected=$(cut -d' ' -f1 "$work/$asset.sha256")
  actual=$(sha256 "$work/$asset")
  [ "$expected" = "$actual" ] || die "checksum mismatch for $asset (expected $expected, got $actual)"
  verify_signature
  tar -xzf "$work/$asset" -C "$work"
fi
[ -x "$pkg/mhc" ] || die "archive does not contain $pkg_name/mhc"
[ -x "$pkg/mhc-launcher" ] || die "archive does not contain $pkg_name/mhc-launcher"
[ -f "$pkg/manifest.json" ] || die "archive does not contain $pkg_name/manifest.json"

new=$(payload_version "$pkg/mhc")
valid_version "$new" || die "cannot determine the packaged mhc version (got '$new')$(probe_report)"

# Pointer state before this install. An unusable pointer is set aside and never restored.
old_current=""
old_previous=""
had_pointer=0
if [ -f "$install_dir/current.json" ]; then
  if read_pointer "$install_dir/current.json"; then
    had_pointer=1
    cp "$install_dir/current.json" "$work/current.json.old"
  else
    say "Warning: $install_dir/current.json is damaged; replacing it (copy kept as .current.json.bad)."
    cp "$install_dir/current.json" "$install_dir/.current.json.bad"
  fi
fi

# Without a pointer, manifest.json beside mhc marks a flat legacy install. A root that has packages under
# versions/ but no such manifest only lost its pointer.
flat=""
if [ "$had_pointer" = 0 ] && [ -f "$install_dir/mhc" ] && [ ! -L "$install_dir/mhc" ]; then
  if [ -f "$install_dir/manifest.json" ]; then
    flat=$(payload_version "$install_dir/mhc")
    # versions/<flat> without a payload is a migration that was interrupted; it is continued.
    if ! valid_version "$flat" || [ "$flat" = "$new" ] || [ -e "$install_dir/versions/$flat/mhc" ]; then
      die "cannot safely migrate the existing flat installation; use a separate MHC_INSTALL_DIR"
    fi
  else
    packages=0
    for entry in "$install_dir/versions"/*/; do [ ! -d "$entry" ] || packages=1; done
    [ "$packages" = 1 ] || die "$install_dir/mhc does not belong to an mhc install; use a separate MHC_INSTALL_DIR"
  fi
elif [ "$had_pointer" = 0 ] && [ -f "$install_dir/manifest.json" ]; then
  # A migration killed before its last move left only the manifest behind.
  for entry in "$install_dir/versions"/*/; do
    [ -f "$entry/mhc" ] && [ ! -e "$entry/manifest.json" ] || continue
    mv "$install_dir/manifest.json" "$entry/manifest.json"
    old_previous=$(basename "$entry")
    break
  done
fi

mkdir -p "$install_dir/versions"

# 1. Publish the package as versions/<new>. An identical package is reused and a damaged one is replaced.
#    Its lock file exists first, so that sessions of users who cannot write here can still share it.
dest="$install_dir/versions/$new"
version_lock="$dest.lock"
exec 8>>"$version_lock"
# An older mhc may have created it under a umask that keeps other users out; only its owner can change that.
chmod 644 "$version_lock" 2>/dev/null || :
if [ ! -e "$dest" ]; then
  mv "$pkg" "$dest" || die "cannot install package into $dest"
elif same_package "$pkg" "$dest"; then
  say "mhc $new is already installed; reusing it."
elif is_damaged "$dest"; then
  lock_or_die "mhc $new is damaged but in use; close all mhc sessions and run this again" <&8
  # A session that may not open the lock file holds the folder instead.
  exec 7<"$dest"
  lock_or_die "mhc $new is damaged but in use; close all mhc sessions and run this again" <&7
  say "The installed mhc $new is damaged; replacing it."
  damaged="$install_dir/.damaged-$new-${work##*.}"
  mv "$dest" "$damaged" || die "cannot move the damaged package $dest"
  mv "$pkg" "$dest" || die "cannot install package into $dest"
  rm -rf "$damaged" || say "Warning: cannot remove $damaged"
else
  die "version $new already exists with different content; published packages are immutable"
fi
# Sessions of this version may start again.
exec 7<&- 8>&-

previous="$old_previous"
[ "$had_pointer" = 0 ] || [ "$old_current" = "$new" ] || previous="$old_current"
switching=1

# 2. Migrate a flat legacy root: every visible top-level entry of the old package moves into versions/<old>. mhc and
#    then manifest.json go last: until then they mark the root as flat, so a killed migration can be continued.
if [ -n "$flat" ]; then
  say "Migrating the existing flat install ($flat) into versions/$flat..."
  mkdir -p "$install_dir/versions/$flat"
  migrating="$flat"
  for entry in "$install_dir"/*; do
    [ -e "$entry" ] || [ -L "$entry" ] || continue
    name="${entry##*/}"
    case "$name" in versions | current.json | mhc | manifest.json) continue ;; esac
    mv "$entry" "$install_dir/versions/$flat/$name"
  done
  mv "$install_dir/mhc" "$install_dir/versions/$flat/mhc"
  mv "$install_dir/manifest.json" "$install_dir/versions/$flat/manifest.json"
  previous="$flat"
fi
[ "$previous" != "$new" ] || previous=""

# 3. Prepare the launcher, when it differs, and the pointer.
launcher="$install_dir/mhc"
if [ ! -x "$launcher" ] || ! cmp -s "$dest/mhc-launcher" "$launcher"; then
  cp "$dest/mhc-launcher" "$work/launcher.new"
  chmod 755 "$work/launcher.new"
  [ ! -e "$launcher" ] || cp -p "$launcher" "$work/launcher.old"
fi
if [ -n "$previous" ]; then previous_json="\"$previous\""; else previous_json=null; fi
printf '{"schemaVersion":1,"current":"%s","previous":%s}\n' "$new" "$previous_json" > "$work/current.json.new"
# A power loss after the switch must not find a pointer to files that never reached the disk.
sync

# 4. Switch: pointer first, because either launcher can read it. Renames only, so a running launcher keeps its file.
mv -f "$work/current.json.new" "$install_dir/current.json"
if [ -e "$work/launcher.new" ]; then
  if [ -e "$launcher" ]; then new_launcher=replaced; else new_launcher=created; fi
  mv -f "$work/launcher.new" "$launcher"
fi

installed=$(payload_version "$launcher")
[ "$installed" = "$new" ] ||
  die "installed launcher reports '$installed', expected '$new'; the previous state was restored$(probe_report)"
switching=0

ln -sfn "$launcher" "$bin_dir/mhc"

say "Installed mhc $installed to $install_dir"
case ":$PATH:" in
  *":$bin_dir:"*) say "Run: mhc" ;;
  *)
    profile="$HOME/.profile"
    case "${SHELL:-}" in
      */zsh) profile="$HOME/.zshrc" ;;
      */bash) if [ "$(uname -s)" = Darwin ]; then profile="$HOME/.bash_profile"; else profile="$HOME/.bashrc"; fi ;;
    esac
    case "${SHELL:-}" in
      */fish) say "Add $bin_dir to your PATH, e.g.: fish_add_path \"$bin_dir\"" ;;
      *) say "Add $bin_dir to your PATH, e.g.: echo 'export PATH=\"$bin_dir:\$PATH\"' >> \"$profile\"" ;;
    esac
    say "Then open a new terminal and run: mhc"
    ;;
esac
