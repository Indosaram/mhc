# Releasing mhc

One release = three targets. `scripts/release-all.sh <version>` builds, signs, and
publishes them; this document explains the parts that have gone wrong before.

## Release matrix

| target | built on | script | driver setting |
|---|---|---|---|
| `linux-x86_64` | this machine | `scripts/release-linux.sh` | none |
| `windows-x86_64` | the Windows builder, over ssh | `scripts/release-windows.ps1` | `MHC_WIN_HOST` |
| `macos-aarch64` | the Apple Silicon builder, over ssh | `scripts/release-macos.sh` | `MHC_MAC_HOST` |

Never build or publish `linux-aarch64` or `macos-x86_64`. They are not release
targets even though `.github/workflows/release.yml` lists them. Check the previous
release's asset list before building.

Each target ships one package, `mhc-<target>`; there is no second profile and no variant
suffix. Asset names carry no version so `releases/latest/download/<name>` always resolves.

## Configuration

Host names, host paths and ssh details are deliberately not tracked here (see
`AGENTS.md`: the private build-host note is untracked local state). The driver reads
them from the environment, or from a file you name with `MHC_RELEASE_ENV`, which is
sourced when set. Keep that file outside the repository, or inside a gitignored
local directory, so the real values cannot be committed.

| variable | meaning |
|---|---|
| `MHC_WIN_HOST` | **required**; ssh destination of the Windows builder |
| `MHC_MAC_HOST` | **required**; ssh destination of the Apple Silicon builder |
| `MHC_MAC_SIGN_HOST` | **required** for signing/publishing; ssh destination of the macOS host that runs `codesign` and `xcrun notarytool` (kept separate from `MHC_MAC_HOST` when the builder does not hold the signing identity or notary credentials) |
| `MHC_MAC_SIGN_BASE` | scratch base directory on the signing mac; default `$HOME/build` (must not contain spaces) |
| `MHC_MAC_SIGN_ENV` | optional shell file located on `MHC_MAC_SIGN_HOST`, sourced before `scripts/release-macos-sign.sh` |
| `MHC_MAC_SIGN_IDENTITY` | Developer ID Application certificate name or 40-hex SHA-1 (set in `MHC_MAC_SIGN_ENV` or forwarded from the driver env) |
| `MHC_MAC_SIGN_TEAM_ID` | optional 10-character Apple Team ID checked on every signed executable (auto-parsed when the identity ends with `(TEAMID)`) |
| `MHC_MAC_NOTARY_PROFILE` | `xcrun notarytool` keychain profile name (mutually exclusive with the API key triplet below) |
| `MHC_MAC_NOTARY_KEY`, `MHC_MAC_NOTARY_KEY_ID`, `MHC_MAC_NOTARY_ISSUER` | App Store Connect API `.p8` key path (on the signing mac), key ID and issuer UUID |
| `MHC_MAC_KEYCHAIN` | optional keychain path on the signing mac; default `~/Library/Keychains/login.keychain-db` |
| `MHC_MAC_KEYCHAIN_PASSWORD_FILE` | optional path (on the signing mac) holding the keychain password for unattended SSH unlock |
| `MHC_ALLOW_UNSIGNED_MACOS` | set to `1` with `--build-only` to skip macOS signing/notarization during local diagnostics; rejected for published releases |
| `MHC_WIN_BASE` | base directory on the Windows builder; default `%USERPROFILE%/build` |
| `MHC_MAC_BASE` | base directory on the mac; default `$HOME/build` |
| `MHC_MAC_PROXY_PORT` | optional; for a mac builder without direct internet, run `scripts/release-http-proxy.mjs` (HTTP CONNECT) on this port here, forward it over ssh (`-R`) and export `HTTPS_PROXY`/`HTTP_PROXY` for the mac fetch and build |
| `MHC_WIN_TARGET_DIR` | cargo cache on the Windows builder; default `%USERPROFILE%/build/mhc-release-target` |
| `MHC_MAC_TARGET_DIR` | cargo cache on the mac; default `$HOME/build/mhc-release-target` |
| `MHC_WIN_PROTOC` | `protoc.exe` on the Windows builder; forwarded as `-ProtocPath` |
| `MHC_RELEASE_OUT` | parent of this run's asset directory; default `~/.cache/mhc-release` |
| `MHC_RELEASE_TARGET_DIR` | shared cargo cache; default `<MHC_RELEASE_CACHE>/target` |
| `MHC_RELEASE_TMPDIR` | scratch space on this machine; default `$TMPDIR`, then `/var/tmp` |
| `MHC_RELEASE_CACHE` | holds the reusable Linux checkout (`src`), cargo cache (`target`) and the run lock (`release.lock`); default `~/.cache/mhc-release-build` |
| `MHC_RELEASE_SCCACHE_PORT` | port of the release build's own sccache server on every builder; default `4237` |
| `MHC_RELEASE_KEY`, `MHC_RELEASE_PUBKEY` | minisign private and public key |
| `MHC_RELEASE_PASSWORD_FILE` | password for an encrypted minisign key; defaults to `~/.config/mhc-release/password`, fed on stdin so signing is non-interactive |
| `MHC_RELEASE_RUN` | existing run directory to reuse: skips all three build stages and finishes signing/publishing |
| `MHC_RELEASE_ENV` | file holding the above; sourced when set |

The driver itself needs `bash`, `git`, `node`, `bun`, `gh`, `minisign`, `ssh` and
`scp`. `MHC_WIN_BASE`, `MHC_MAC_BASE` and `MHC_MAC_SIGN_BASE` must not contain spaces:
the assets are collected with scp, which passes its remote path through verbatim.

### Output is never a directory the operator already owns

`MHC_RELEASE_OUT` names the *parent* of the run directory, not the output directory
itself. The driver makes one `mktemp -d` directory under it, writes everything
there, and removes only that directory after publishing. A release therefore never
deletes unrelated files that happen to sit in a directory the operator named, and
`--build-only` keeps the run directory and prints its path instead.

## One commit per release

All three targets are built from one commit, and nothing else in this checkout can
reach an artifact:

- The driver requires `main` with `HEAD == origin/main` and records that commit. A
  working tree with uncommitted or untracked changes is reported and otherwise
  ignored: the release is the commit, not the checkout.
- Linux used to build straight from the working tree, so staged-but-uncommitted
  files could ship from one target and not from the other two. It now fetches the
  recorded SHA into the reusable checkout `<MHC_RELEASE_CACHE>/src`, forces it onto that
  commit, runs `git clean -qdf`, checks its `HEAD`, and builds there. The fetch is by commit, not by branch, so the
  checkout cannot hold anything the commit does not.
- The Windows and mac builders fetch the recorded commit, run `git clean -qdf`, and
  only then confirm `git rev-parse HEAD`, so neither a leftover untracked file from an
  earlier run nor a checkout parked on another commit can reach an artifact.
- The omowright pin is read from the commit itself
  (`git show <commit>:assets/omo-latest/manifest.json`), not from the working tree,
  so the manifest that ships is the manifest that was committed.
- Packaging refuses a skill file whose size or sha256 differs from that manifest. Every change to a
  shipped skill file needs its new values there; `bun tools/package-native.mjs --self-test` names the
  files that are out of date, so run it before tagging.
- `CARGO_TARGET_DIR` is pinned to the shared cache (`MHC_RELEASE_TARGET_DIR`, default
  under `MHC_RELEASE_CACHE`, relative paths taken from the repository root) before the
  Linux checkout builds. It survives the removal of the run directory.

## Versioning

A same-day follow-up release appends `.1` (`v2026.11.12` then `v2026.11.12.1`),
following the `v2026.10.25.1` precedent. `MHC_BUILD_VERSION` carries it in.

## Tags

A release tag must point at the commit that was built.

- Before building, and again before publishing, the driver reads `refs/tags/v<version>`
  from origin with `git ls-remote` (a `--build-only` run does neither). A failed lookup
  stops the run: mistaking an unreachable remote for "no tag" would create the tag at
  whatever `main` holds when the upload finishes. An annotated tag is compared by its
  peeled commit.
- An existing tag on another commit stops the run. The assets would otherwise be
  attached to different sources; take the next version instead, and do not move a
  published tag.
- A tag that does not exist yet is created by `gh release create` with
  `--target <built commit>`. Without `--target`, gh creates the tag from the latest
  state of the default branch, which can move while the build runs. An existing tag
  is passed `--verify-tag` instead, so gh can neither create nor move one.
- After publishing, the driver reads the tag's commit back and fails the run if it
  is not the built commit.

## Host traps

These have each cost a release round trip. The scripts encode the fixes; read this
before hand-running anything.

### All hosts: the stale target directory

`MHC_BUILD_VERSION` only feeds the version string. If `CARGO_TARGET_DIR` already
holds a build of the same source, cargo considers the crate fresh and never
re-runs, so packaging happily archives the *previous* release's binary under the
new name. Every build stage therefore asserts `mhc --version` before packaging.
If the assertion fails, clear the target directory — do not "fix" it by bumping
the version by hand.

Each remote builder keeps one such directory across releases (`MHC_WIN_TARGET_DIR`,
`MHC_MAC_TARGET_DIR`) instead of a fresh `target/` inside every run's source copy.
A per-run directory is cold by construction: the run name changes each time, so
cargo recompiled the whole tree and, on the mac, filled the disk. The version
assertion above is what makes sharing the cache safe.

The source checkout is reused the same way (`<MHC_RELEASE_CACHE>/src`,
`MHC_WIN_BASE/mhc-release-src`, `MHC_MAC_BASE/mhc-release-src`). Cargo keys each
workspace crate's artifacts by its absolute path, so a checkout at a new path per run
recompiled every workspace crate even with the target directory warm. Because these
trees are shared, `release-all.sh` holds `<MHC_RELEASE_CACHE>/release.lock` for the
whole run and refuses to start a second one.

### sccache in release builds

Each build stage starts its own sccache server on `MHC_RELEASE_SCCACHE_PORT` and stops it
when the stage ends, success or not. The shared server on the default port also serves
interactive sessions; it hung one Windows release for an hour and died in the middle of a
Linux one, after which every crate waited out a timeout before compiling without it. The
release server never idles out: sccache's idle timer counts request arrivals only, so a
long crate could outlive it.

sccache-dist is not used on any builder. Its workers receive only the declared compile
inputs, so a proc macro that reads a file next to its crate (`wayland-scanner` reading
`wayland.xml`) panicked there and failed the build; cargo also runs one job per local core,
so it added round trips rather than parallelism. On each host the wrapper must keep an
already-set `SCCACHE_SERVER_PORT` and `SCCACHE_IDLE_TIMEOUT`.

### Windows: do not rely on the SSH login shell

A Windows ssh account may land in cmd.exe, in Windows PowerShell 5.1, or in pwsh,
depending on `DefaultShell` in `sshd_config`. Assuming PowerShell is what broke the
driver: it sent `'$env:USERPROFILE'` and a `pwsh ... -File` command line, and on a host
whose login shell is cmd the variable was never expanded and the quoting was mangled.

Pass everything as `powershell -NoProfile -ExecutionPolicy Bypass -EncodedCommand
<base64>`, where `<base64>` is the script encoded as UTF-16LE (see `win_ps` in
`scripts/release-all.sh`). The login shell only has to hand one opaque argument to
`powershell`, so neither the quoting nor the variable syntax depends on what that
shell is. Wrapping a build in `cmd /c "..."` or appending `> log 2>&1` still gets
parsed by whatever shell is active and mangles the arguments; let
`scripts/release-windows.ps1` do its own logging instead.

The checkout preparation, the `git rev-parse HEAD` check and the cleanup travel the
same way (`Test-Path`, `New-Item -Force`, `git -C`, `Remove-Item -Recurse -Force`).
cmd.exe's `if exist`, `cd /d` and `rmdir /s /q` fail there before the build script is
ever reached.

### Windows: protoc is not on the SSH PATH

`maho-ai/build.rs` compiles vendored protobuf schemas and needs `protoc`. It is
installed on the builder, but an SSH session does not inherit the PATH entry, so the
build dies with `Could not find protoc`. Point `MHC_WIN_PROTOC` at the executable
(the driver forwards `-ProtocPath`), pass `-ProtocPath` when running the script by
hand, or set `PROTOC`; `release-windows.ps1` also prepends its directory to `PATH`.

### Windows: PowerShell error handling

`$ErrorActionPreference = "Stop"` does not observe native exit codes, and cargo
writes ordinary progress ("Downloading crates ...") to stderr — under `Stop`
PowerShell treats that progress as a fatal error and kills the build mid-flight.
`release-windows.ps1` uses `Continue` plus an explicit `$LASTEXITCODE` check
after every step.

### Windows: schtasks does not launch the build

`schtasks /run` reports success while the task stays in "Ready" and never
starts; no work directory appears. Drive the build over SSH directly.

### macOS: the executable bit is not committed

`scripts/release-macos.sh` was committed as mode `100644`, so a fresh clone has
it non-executable. Invoking it as `./scripts/release-macos.sh` fails, and because
the driver lacked `set -e` the failure was silent: the MIT profile still built
while the SUL archive was never produced. The mode is now `100755`, and callers
invoke `bash scripts/release-*.sh` so a lost bit can never break a build again.

### macOS: the builder is often unreachable

The Apple Silicon builder is frequently offline. When direct SSH times out, do
**not** substitute another machine, do not invent a replacement target, and do not
ask which host to use. The alternate routes to that machine — relay or remote-session
tooling, its identifiers, and the rule that its panes are agents rather than shells —
are the operator's own business and belong in the untracked private note `AGENTS.md`
names, never in this repository. The driver stops with an explicit error naming the
environment variable to set.

### All hosts: run the scripts from inside the repo

`release-windows.ps1` reads `assets/omo-latest/manifest.json` relative to the
repository root, so invoking a copy that lives outside the checkout fails on the
manifest lookup. It now resolves the manifest to an absolute path and reports
when it is missing. The driver always runs the scripts from the checkout of the
built commit.

## Signing and publishing

### macOS Developer ID signing and notarization

`scripts/release-macos.sh` leaves binaries linker ad-hoc signed unless
`MHC_MAC_SIGN_IDENTITY` or `MHC_MAC_SIGN_ENV` is set. `scripts/release-all.sh` refuses to
publish without `MHC_MAC_SIGN_HOST`: during preflight it streams `scripts/release-macos-sign.sh`,
`scripts/package-archive.sh` and `tools/package-native.mjs` from the release commit to the
signing mac and verifies both non-interactive `codesign` access (with a probe binary) and
`xcrun notarytool history` before starting any compilation.

After `mhc-macos-aarch64.tar.gz` is built, `scripts/release-macos-sign.sh`:

1. Verifies the unpacked archive against `manifest.json` and rejects any Mach-O binary outside `manifest.executables`.
2. Strips stray extended attributes and signs every declared executable with `--options runtime --timestamp`.
3. Checks `codesign --verify --strict`, hardened runtime flag, timestamp, absence of `adhoc`/`linker-signed`, expected Team ID and `mhc --version`.
4. Submits the signed executables in a temporary zip via `xcrun notarytool submit --wait --output-format json` and fails closed unless the parsed JSON `status` is `Accepted`.
5. Updates `manifest.executables` via `bun tools/package-native.mjs --refresh-executables` (which re-runs full verification) and repacks with `scripts/package-archive.sh`.

Non-interactive SSH sessions on macOS do not inherit the unlocked GUI login keychain. Unlock
it beforehand (`security unlock-keychain ~/Library/Keychains/login.keychain-db`) or point
`MHC_MAC_KEYCHAIN_PASSWORD_FILE` at a mode-`600` file on the signing mac. When resuming a
run via `MHC_RELEASE_RUN`, `.macos-signed.sha256` inside the run directory avoids repeating
notarization when the tarball's SHA-256 still matches, and automatically re-signs if a new
unsigned tarball was dropped in (for instance after building macOS manually over a relay).

Updates and installers replace the root launcher when the package carries a different one, and put the
old one back when the new one fails its check. `mhc update` on the latest version and a session start
with `autoUpdate` on do the same, so an older launcher needs no manual copy.

### Archive minisign signing and GitHub Release

The real minisign key lives at `~/.config/mhc-release/mhc-release.key` with its
password beside it; the public half is published as `mhc-release.pub`. Sign each
`.tar.gz` and `.zip` (`.minisig`), write a `.sha256` per asset, upload everything
to a draft release, then publish it. Re-running for an existing tag replaces the
assets: `gh workflow run release -f tag=<tag>`. `release-all.sh` itself only accepts
an existing tag that already points at the commit it built.

## After the release

`release-all.sh` removes the run directory it created and the per-run staging directories
on both remote hosts. The reusable checkouts stay, like the cargo caches. Shared compile
caches stay unless disk is short. A `--build-only` run keeps its run directory and prints where it is;
delete it by hand. A run that failed after the assets were
built can be resumed with `MHC_RELEASE_RUN=<run directory>`; that run still signs and
publishes the assets, but unlike the normal path its directory is not removed automatically,
so delete it once the release is verified. Remote staging directories use `rel-` followed by the
unique run directory name under `MHC_WIN_BASE` and `MHC_MAC_BASE`. After a failure during
publishing, check the release and tag before retrying.
