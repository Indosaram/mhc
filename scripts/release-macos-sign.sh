#!/usr/bin/env bash
# Sign every Mach-O executable in a staged mhc macOS release tarball with a Developer ID
# Application certificate (hardened runtime + secure timestamp), submit the signed executables
# to Apple's notarization service and wait for Accepted, refresh manifest.json executable
# digests via tools/package-native.mjs, and re-archive via scripts/package-archive.sh.
#
# Usage:
#   scripts/release-macos-sign.sh --preflight
#   scripts/release-macos-sign.sh <archive.tar.gz> [output-archive.tar.gz]
#
# Required environment:
#   MHC_MAC_SIGN_IDENTITY          Developer ID Application name or 40-hex SHA-1
#   And ONE of the following notarization credential forms:
#     1) MHC_MAC_NOTARY_PROFILE    keychain profile stored via `xcrun notarytool store-credentials`
#     2) MHC_MAC_NOTARY_KEY + MHC_MAC_NOTARY_KEY_ID + MHC_MAC_NOTARY_ISSUER
#
# Optional environment:
#   MHC_MAC_SIGN_TEAM_ID           expected 10-character Apple Team ID (auto-extracted when the
#                                  identity string ends with "(TEAMID)")
#   MHC_MAC_KEYCHAIN               keychain path for unlock/lookup (default: ~/Library/Keychains/login.keychain-db)
#   MHC_MAC_KEYCHAIN_PASSWORD_FILE path to a file holding the keychain password (read without echoing)
set -euo pipefail

# Non-interactive macOS SSH sessions often omit user tool directories from PATH.
export PATH="$PATH:$HOME/.bun/bin:$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin"

die() { echo "release-macos-sign: $*" >&2; exit 1; }
usage() {
  echo "usage: release-macos-sign.sh --preflight" >&2
  echo "       release-macos-sign.sh <archive.tar.gz> [output-archive.tar.gz]" >&2
  exit 2
}

mode="sign"
archive=""
output=""
case "${1:-}" in
  --preflight)
    [ "$#" -eq 1 ] || usage
    mode="preflight"
    ;;
  "" | -h | --help)
    usage
    ;;
  *)
    archive="$1"
    output="${2:-$1}"
    [ "$#" -le 2 ] || usage
    ;;
esac

[ "$(uname -s)" = "Darwin" ] || die "must run on macOS (got $(uname -s))"
for cmd in codesign xcrun ditto bun tar file /usr/bin/security xattr; do
  command -v "$cmd" >/dev/null 2>&1 || die "required tool not found: $cmd"
done

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
[ -f "$repo/tools/package-native.mjs" ] || die "missing $repo/tools/package-native.mjs"
[ -f "$repo/scripts/package-archive.sh" ] || die "missing $repo/scripts/package-archive.sh"

identity="${MHC_MAC_SIGN_IDENTITY:-}"
[ -n "$identity" ] || die "set MHC_MAC_SIGN_IDENTITY to your Developer ID Application certificate (name or SHA-1)"

team_id="${MHC_MAC_SIGN_TEAM_ID:-}"
if [ -z "$team_id" ] && [[ "$identity" =~ \(([A-Z0-9]{10})\)$ ]]; then
  team_id="${BASH_REMATCH[1]}"
fi

notary_profile="${MHC_MAC_NOTARY_PROFILE:-}"
notary_key="${MHC_MAC_NOTARY_KEY:-}"
notary_key_id="${MHC_MAC_NOTARY_KEY_ID:-}"
notary_issuer="${MHC_MAC_NOTARY_ISSUER:-}"
notary_args=()
if [ -n "$notary_profile" ]; then
  if [ -n "$notary_key$notary_key_id$notary_issuer" ]; then
    die "set either MHC_MAC_NOTARY_PROFILE or MHC_MAC_NOTARY_KEY/KEY_ID/ISSUER, not both"
  fi
  notary_args=(--keychain-profile "$notary_profile")
elif [ -n "$notary_key$notary_key_id$notary_issuer" ]; then
  [ -n "$notary_key" ] && [ -n "$notary_key_id" ] && [ -n "$notary_issuer" ] \
    || die "API key notarization requires all three of MHC_MAC_NOTARY_KEY, MHC_MAC_NOTARY_KEY_ID and MHC_MAC_NOTARY_ISSUER"
  [ -f "$notary_key" ] || die "MHC_MAC_NOTARY_KEY not found: $notary_key"
  notary_args=(--key "$notary_key" --key-id "$notary_key_id" --issuer "$notary_issuer")
else
  die "set MHC_MAC_NOTARY_PROFILE (or MHC_MAC_NOTARY_KEY, MHC_MAC_NOTARY_KEY_ID and MHC_MAC_NOTARY_ISSUER)"
fi

keychain="${MHC_MAC_KEYCHAIN:-$HOME/Library/Keychains/login.keychain-db}"
keychain_explicit=0
[ -n "${MHC_MAC_KEYCHAIN:-}" ] && keychain_explicit=1
keychain_args=()
[ "$keychain_explicit" -eq 1 ] && keychain_args=(--keychain "$keychain")
if [ "$keychain_explicit" -eq 1 ] && [ -n "$notary_profile" ]; then
  notary_args+=(--keychain "$keychain")
fi

if [ -n "${MHC_MAC_KEYCHAIN_PASSWORD_FILE:-}" ]; then
  [ -f "$MHC_MAC_KEYCHAIN_PASSWORD_FILE" ] \
    || die "MHC_MAC_KEYCHAIN_PASSWORD_FILE not found: $MHC_MAC_KEYCHAIN_PASSWORD_FILE"
  IFS= read -r keychain_pw < "$MHC_MAC_KEYCHAIN_PASSWORD_FILE" || [ -n "${keychain_pw:-}" ]
  keychain_pw="${keychain_pw%$'\r'}"
  [ -n "$keychain_pw" ] || die "MHC_MAC_KEYCHAIN_PASSWORD_FILE is empty: $MHC_MAC_KEYCHAIN_PASSWORD_FILE"
  if ! /usr/bin/security unlock-keychain -p "$keychain_pw" "$keychain" >/dev/null 2>&1; then
    unset keychain_pw
    die "failed to unlock keychain: $keychain"
  fi
  unset keychain_pw
fi

if [ "$keychain_explicit" -eq 1 ]; then
  identities=$(/usr/bin/security find-identity -v -p codesigning "$keychain" 2>&1) \
    || die "could not inspect codesigning identities in $keychain"
else
  identities=$(/usr/bin/security find-identity -v -p codesigning 2>&1) \
    || die "could not inspect codesigning identities"
fi
match_count=$(printf '%s\n' "$identities" | grep -Fc -- "$identity" || true)
[ "$match_count" -ge 1 ] || die "signing identity not found in keychain: $identity"
if [ "$match_count" -gt 1 ]; then
  die "signing identity matched $match_count keychain entries ($identity); pass its unique 40-hex SHA-1"
fi

work="$(mktemp -d "${TMPDIR:-/tmp}/mhc-sign-XXXXXX")"
trap 'rm -rf "$work"' EXIT

verify_signed_macho() {
  local target=$1
  local label=$2
  codesign --verify --strict --verbose=2 "$target" >/dev/null 2>&1 \
    || die "codesign --verify failed for $label"
  local info
  info=$(codesign -dvv "$target" 2>&1) \
    || die "codesign -dvv failed for $label"
  printf '%s\n' "$info" | grep -q '^Authority=Developer ID Application:' \
    || die "$label is not signed with a Developer ID Application certificate"
  printf '%s\n' "$info" | grep -Eq '^CodeDirectory .*flags=.*\(([^)]*,)?runtime(,[^)]*)?\)' \
    || die "$label is missing hardened runtime flag"
  printf '%s\n' "$info" | grep -q '^Timestamp=' \
    || die "$label is missing a secure timestamp"
  if printf '%s\n' "$info" | grep -Eq '^Signature=adhoc|linker-signed|^TeamIdentifier=not set$'; then
    die "$label still carries an ad-hoc or teamless signature"
  fi
  if [ -n "$team_id" ]; then
    printf '%s\n' "$info" | grep -qx "TeamIdentifier=$team_id" \
      || die "$label TeamIdentifier does not match expected $team_id"
  fi
}

smoke_sign() {
  local probe="$work/codesign-probe"
  if command -v cc >/dev/null 2>&1; then
    printf 'int main(void) { return 0; }\n' > "$work/codesign-probe.c"
    cc -o "$probe" "$work/codesign-probe.c" \
      || die "failed to compile codesign preflight probe"
  else
    local probe_src=""
    for candidate in /usr/bin/true /bin/echo; do
      if [ -f "$candidate" ]; then
        probe_src="$candidate"
        break
      fi
    done
    [ -n "$probe_src" ] || die "no compiler or system Mach-O binary found for codesign preflight probe"
    cp "$probe_src" "$probe"
  fi
  chmod u+w "$probe"
  xattr -c "$probe" 2>/dev/null || true
  local out rc=0
  out=$(codesign --force --sign "$identity" ${keychain_args[@]+"${keychain_args[@]}"} --options runtime --timestamp "$probe" 2>&1) || rc=$?
  if [ "$rc" -ne 0 ]; then
    if printf '%s' "$out" | grep -Eq 'errSecInternalComponent|User interaction is not allowed|keychain.*locked'; then
      die "codesign cannot access the private key in $keychain (locked or ACL blocks non-interactive SSH). Unlock it with \`security unlock-keychain $keychain\` or configure MHC_MAC_KEYCHAIN_PASSWORD_FILE. Raw error: $out"
    fi
    die "codesign preflight probe failed: $out"
  fi
  verify_signed_macho "$probe" "codesign preflight probe"
}

check_notary_auth() {
  local out rc=0
  out=$(xcrun notarytool history ${notary_args[@]+"${notary_args[@]}"} --output-format json 2>&1) || rc=$?
  if [ "$rc" -ne 0 ]; then
    if printf '%s' "$out" | grep -Eq 'keychainLocked|User interaction is not allowed'; then
      die "notarytool cannot read credentials because the keychain is locked ($keychain). Unlock it with \`security unlock-keychain $keychain\` or configure MHC_MAC_KEYCHAIN_PASSWORD_FILE. Raw error: $out"
    fi
    die "notarytool preflight failed: $out"
  fi
}

if [ "$mode" = "preflight" ]; then
  smoke_sign
  check_notary_auth
  echo "release-macos-sign: preflight ok (identity matched${team_id:+, team $team_id}, notary auth valid)"
  exit 0
fi

[ -f "$archive" ] || die "archive not found: $archive"
archive_abs="$(cd "$(dirname "$archive")" && pwd)/$(basename "$archive")"
out_dir="$(dirname "$output")"
mkdir -p "$out_dir"
out_abs="$(cd "$out_dir" && pwd)/$(basename "$output")"

mkdir -p "$work/dist" "$work/notary-bins"
tar -xzf "$archive_abs" -C "$work/dist"

top_entries=()
while IFS= read -r entry; do
  [ -n "$entry" ] && top_entries+=("$entry")
done < <(find "$work/dist" -mindepth 1 -maxdepth 1 -exec basename {} \; | sort)
[ -n "${top_entries+x}" ] && [ "${#top_entries[@]}" -eq 1 ] || die "archive must contain exactly one top-level directory"
top="${top_entries[0]}"
stage="$work/dist/$top"
[ -d "$stage" ] || die "archive top-level entry is not a directory: $top"
[ -f "$stage/manifest.json" ] || die "archive lacks $top/manifest.json"

bun "$repo/tools/package-native.mjs" --verify-only "$stage" >/dev/null

executables=()
while IFS= read -r rel; do
  [ -n "$rel" ] && executables+=("$rel")
done < <(bun -e '
  const m = await Bun.file(process.argv[1]).json();
  if (!Array.isArray(m.executables) || m.executables.length === 0) process.exit(1);
  for (const e of m.executables) {
    if (!e || typeof e.path !== "string" || e.path.length === 0 || e.path.includes("..") || e.path.startsWith("/")) process.exit(1);
    console.log(e.path);
  }
' "$stage/manifest.json") || die "could not read manifest.executables from $top/manifest.json"

xattr -cr "$stage" 2>/dev/null || true

unexpected_macho=$(find "$stage" -type f -print0 | xargs -0 file --separator $'\t' | bun -e '
  const stage = process.argv[1].replace(/\/+$/, "") + "/";
  const declared = new Set(JSON.parse(await Bun.file(stage + "manifest.json").text()).executables.map((e) => e.path));
  const text = await Bun.stdin.text();
  const extra = [];
  for (const line of text.split("\n")) {
    const tab = line.indexOf("\t");
    if (tab === -1) continue;
    const full = line.slice(0, tab);
    const desc = line.slice(tab + 1);
    if (!desc.includes("Mach-O")) continue;
    const rel = full.startsWith(stage) ? full.slice(stage.length) : full;
    if (!declared.has(rel)) extra.push(rel);
  }
  if (extra.length > 0) console.log(extra.join("\n"));
' "$stage")
[ -z "$unexpected_macho" ] || die "found Mach-O binary outside manifest.executables: $unexpected_macho"

echo "release-macos-sign: signing ${#executables[@]} executable(s) in $top"
for rel in "${executables[@]}"; do
  target="$stage/$rel"
  [ -f "$target" ] && [ ! -L "$target" ] || die "declared executable missing or symlink: $rel"
  out=""
  rc=0
  out=$(codesign --force --sign "$identity" ${keychain_args[@]+"${keychain_args[@]}"} --options runtime --timestamp "$target" 2>&1) || rc=$?
  if [ "$rc" -ne 0 ]; then
    if printf '%s' "$out" | grep -Eq 'errSecInternalComponent|User interaction is not allowed|keychain.*locked'; then
      die "codesign blocked while signing $rel (keychain $keychain is locked or denies non-interactive access): $out"
    fi
    die "codesign failed for $rel: $out"
  fi
  verify_signed_macho "$target" "$rel"
  dest="$work/notary-bins/$rel"
  mkdir -p "$(dirname "$dest")"
  cp -p "$target" "$dest"
done

expected_ver=$(bun -e 'console.log((await Bun.file(process.argv[1]).json()).versions.mhc)' "$stage/manifest.json")
actual_ver=$("$stage/mhc" --version | tr -d '\r')
[ "$actual_ver" = "$expected_ver" ] \
  || die "signed mhc --version returned '$actual_ver', expected '$expected_ver'"

notary_zip="$work/$top-notary.zip"
ditto -c -k --keepParent "$work/notary-bins" "$notary_zip"
echo "release-macos-sign: submitting $(basename "$notary_zip") to Apple notary service"
notary_out="$work/notary.json"
notary_err="$work/notary.err"
notary_rc=0
xcrun notarytool submit "$notary_zip" ${notary_args[@]+"${notary_args[@]}"} --wait --output-format json >"$notary_out" 2>"$notary_err" || notary_rc=$?

# `notarytool submit --wait` can exit 0 even when status is Invalid; fail closed on parsed JSON.
parsed=$(bun -e '
  const raw = await Bun.file(process.argv[1]).text();
  const start = raw.indexOf("{");
  const end = raw.lastIndexOf("}");
  if (start === -1 || end <= start) {
    console.log(JSON.stringify({ parseError: true }));
    process.exit(0);
  }
  try {
    const obj = JSON.parse(raw.slice(start, end + 1));
    console.log(JSON.stringify({ id: obj.id ?? "", status: obj.status ?? "", message: obj.message ?? "" }));
  } catch {
    console.log(JSON.stringify({ parseError: true }));
  }
' "$notary_out")
status=$(printf '%s' "$parsed" | bun -e 'const d = JSON.parse(await Bun.stdin.text()); console.log(d.status ?? "");')
sub_id=$(printf '%s' "$parsed" | bun -e 'const d = JSON.parse(await Bun.stdin.text()); console.log(d.id ?? "");')
if [ "$notary_rc" -ne 0 ] || [ "$status" != "Accepted" ]; then
  echo "release-macos-sign: notarization did not return Accepted (exit=$notary_rc status=${status:-unknown} id=${sub_id:-unknown})" >&2
  cat "$notary_out" "$notary_err" >&2
  if [ -n "$sub_id" ]; then
    xcrun notarytool log "$sub_id" ${notary_args[@]+"${notary_args[@]}"} 2>&1 | head -n 80 >&2 || true
  fi
  exit 1
fi
echo "release-macos-sign: notarization Accepted (submission $sub_id)"

bun "$repo/tools/package-native.mjs" --refresh-executables "$stage"
rm -f "$work/dist/$top.tar.gz" "$work/dist/$top.tar.gz.sha256"
bash "$repo/scripts/package-archive.sh" "$work/dist" "$top"

tmp_out="$out_dir/.$(basename "$output").signed.$$"
cp "$work/dist/$top.tar.gz" "$tmp_out"
mv -f "$tmp_out" "$out_abs"
if command -v sha256sum >/dev/null 2>&1; then
  (cd "$out_dir" && sha256sum "$(basename "$output")" > "$(basename "$output").sha256")
else
  (cd "$out_dir" && shasum -a 256 "$(basename "$output")" > "$(basename "$output").sha256")
fi
echo "release-macos-sign: wrote signed and notarized $out_abs"
