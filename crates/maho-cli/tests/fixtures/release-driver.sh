set -euo pipefail
driver=$(realpath "$1")
cd "$2"
export HOME="$PWD/home" MHC_RELEASE_OUT="$PWD/out" MHC_RELEASE_CACHE="$PWD/cache" MHC_RELEASE_TMPDIR="$PWD/tmp" MHC_WIN_HOST=win.test MHC_MAC_HOST=mac.test MHC_MAC_SIGN_HOST=sign.test MHC_WIN_BASE=C:/build MHC_MAC_BASE=/build MHC_MAC_SIGN_BASE=/sign-build
export MHC_RELEASE_KEY="$PWD/key" MHC_RELEASE_PUBKEY="$PWD/pub" MHC_RELEASE_ENV='' MHC_RELEASE_TARGET_DIR="$PWD/target" GIT_CONFIG_NOSYSTEM=1
export FIXTURE_ROOT="$PWD" PATH="$PWD/bin:$PATH"
mkdir -p "$HOME" bin out cache/linux-src repo/scripts repo/tools repo/assets/omo-latest sign-remote
touch out/keep cache/linux-src/keep key pub
cp "$driver" repo/scripts/release-all.sh
printf '%s\n' '#!/usr/bin/env bash' 'exit 0' > repo/scripts/release-macos-sign.sh
printf '%s\n' '#!/usr/bin/env bash' 'exit 0' > repo/scripts/package-archive.sh
printf '%s\n' '{}' > repo/tools/package-native.mjs
printf '%s\n' '{"browserRuntime":{"dependency":{"commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}' > repo/assets/omo-latest/manifest.json
printf '%s\n' 'set -eu' 'test "$(git -C "$(dirname "$0")" rev-parse HEAD)" = "$PIN"' 'touch "$2/linux.tar.gz"' > repo/scripts/release-linux.sh
git -C repo init -q -b main
git -C repo add .
git -C repo -c user.name=Fixture -c user.email=fixture@example.test -c commit.gpgsign=false commit -qm initial
PIN=$(git -C repo rev-parse HEAD); export PIN
git clone -q --bare repo origin.git
git -C repo remote add origin "$PWD/origin.git"
printf 'exit 70\n' > repo/scripts/release-linux.sh
printf 'broken\n' > repo/assets/omo-latest/manifest.json
cat > bin/ssh <<'SH'
#!/bin/sh
# The driver sends every Windows command as `powershell ... -EncodedCommand <base64 UTF-16LE>`,
# because a Windows ssh account may land in cmd.exe. Decode the payload before matching: the
# assertions below are about the script the host runs, not about the transport that carried it.
# Decoding is also what keeps the transport honest -- a command sent to the Windows host that is
# not encoded would reintroduce exactly the login-shell assumption the driver stopped making.
for last; do :; done
case "$*" in
  *win.test*)
    case "$last" in
      *'-EncodedCommand '*) ;;
      *) exit 90 ;;
    esac ;;
esac
case "$last" in
  *'-EncodedCommand '*)
    script=$(printf '%s\n' "$last" | sed 's/.*-EncodedCommand //' \
      | base64 -d | iconv -f UTF-16LE -t UTF-8) || exit 89 ;;
  *) script=$* ;;
esac
case "$*" in
  *sign.test*)
    case "$last" in
      *'tar -xf -'*)
        cat >/dev/null
        printf 'stage\n' >> "$FIXTURE_ROOT/sign.log" ;;
      *'release-macos-sign.sh'*'--preflight'*)
        printf 'preflight\n' >> "$FIXTURE_ROOT/sign.log" ;;
      *'release-macos-sign.sh'*)
        test -f "$FIXTURE_ROOT/sign-remote/mhc-macos-aarch64.tar.gz"
        printf 'signed-macos-payload\n' > "$FIXTURE_ROOT/sign-remote/mhc-macos-aarch64.tar.gz"
        sha256sum "$FIXTURE_ROOT/sign-remote/mhc-macos-aarch64.tar.gz" > "$FIXTURE_ROOT/sign-remote/mhc-macos-aarch64.tar.gz.sha256"
        printf 'sign\n' >> "$FIXTURE_ROOT/sign.log" ;;
    esac
    exit 0 ;;
esac
case "$script" in
  *'rmdir /s '*|*'if exist '*|*'cd /d '*|*'cmd /c '*) exit 90 ;;
  *'rev-parse HEAD'*) printf '%s\n' "$PIN" ;;
  # The mac host's ssh exit status is not trusted; the driver reads this marker instead.
  *'__mhc_exit='*) printf '\n__mhc_exit=0\n' ;;
esac
SH
cat > bin/scp <<'SH'
#!/bin/bash
set -eu
src=${@: -2:1}
dest=${!#}
case "$dest" in
  sign.test:*)
    cp "$src" "$FIXTURE_ROOT/sign-remote/mhc-macos-aarch64.tar.gz"
    exit 0 ;;
esac
case "$src" in
  sign.test:*.sha256)
    cp "$FIXTURE_ROOT/sign-remote/mhc-macos-aarch64.tar.gz.sha256" "$dest" ;;
  sign.test:*)
    cp "$FIXTURE_ROOT/sign-remote/mhc-macos-aarch64.tar.gz" "$dest" ;;
  win.test:*)
    touch "$dest/windows.zip" ;;
  *)
    printf 'unsigned-macos-payload\n' > "$dest/mhc-macos-aarch64.tar.gz" ;;
esac
SH
cat > bin/minisign <<'SH'
#!/bin/bash
# Stand-in for minisign: signing writes the signature file named by -x, verification exits 0.
sign=''; sig=''
while (($#)); do
    case "$1" in
        -S) sign=1 ;;
        -x) sig=$2; shift ;;
    esac
    shift
done
[ -n "$sign" ] && touch "$sig"
exit 0
SH
cat > bin/gh <<'SH'
#!/bin/bash
set -eu
if [[ $2 == create ]]; then
    tag=$3; shift 3
    while (($#)); do
        case "$1" in
            --target) test "$2" = "$PIN"; git --git-dir="$FIXTURE_ROOT/origin.git" update-ref "refs/tags/$tag" "$2"; exit ;;
            --verify-tag) test "$(git --git-dir="$FIXTURE_ROOT/origin.git" rev-parse "$tag^{commit}")" = "$PIN"; exit ;;
        esac
        shift
    done
    exit 91
fi
SH
chmod +x bin/*
export EXPECTED_SKIP='' MHC_RELEASE_SKIP_MIT=''
if MHC_MAC_SIGN_HOST='' bash repo/scripts/release-all.sh 1; then exit 93; fi
if MHC_ALLOW_UNSIGNED_MACOS=1 bash repo/scripts/release-all.sh 1; then exit 94; fi
bash repo/scripts/release-all.sh 1
test -f out/keep
test -f cache/linux-src/keep
test "$(git --git-dir=origin.git rev-parse v1)" = "$PIN"
test "$(grep -xc preflight "$FIXTURE_ROOT/sign.log")" -eq 1
test "$(grep -xc sign "$FIXTURE_ROOT/sign.log")" -eq 1
MHC_RELEASE_KEY="$PWD/absent" bash repo/scripts/release-all.sh 2 --build-only
runs=(out/2-*)
test -f "${runs[0]}/unix/linux.tar.gz"
test "$(cat "${runs[0]}/unix/mhc-macos-aarch64.tar.gz")" = "signed-macos-payload"
test -f "${runs[0]}/.macos-signed.sha256"
test -f "${runs[0]}/windows/windows.zip"
if git --git-dir=origin.git show-ref --verify --quiet refs/tags/v2; then exit 95; fi
MHC_RELEASE_RUN="$PWD/${runs[0]}" bash repo/scripts/release-all.sh 2
test "$(git --git-dir=origin.git rev-parse v2)" = "$PIN"
test "$(grep -xc sign "$FIXTURE_ROOT/sign.log")" -eq 2
MHC_RELEASE_KEY="$PWD/absent" MHC_MAC_SIGN_HOST='' MHC_ALLOW_UNSIGNED_MACOS=1 bash repo/scripts/release-all.sh 3 --build-only
unsigned_runs=(out/3-*)
test "$(cat "${unsigned_runs[0]}/unix/mhc-macos-aarch64.tar.gz")" = "unsigned-macos-payload"
git -C repo -c user.name=Fixture -c user.email=fixture@example.test -c commit.gpgsign=false commit -qm next --allow-empty
git -C repo push -q origin main
if bash repo/scripts/release-all.sh 1; then exit 92; fi
