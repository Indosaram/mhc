#Requires -Version 5.1
<#
.SYNOPSIS
  Build the Windows release packages locally, like the CI windows-x86_64 job.

.DESCRIPTION
  Usage: scripts/release-windows.ps1 -Version <version> -OutputDir <dir>
    -Version     MHC_BUILD_VERSION, e.g. 2026.11.12.1
    -OutputDir   receives mhc-windows-x86_64.zip (+ .sha256)
    -ProtocPath  protoc.exe; required because an SSH session does not inherit it
    -OmowrightCommit  the pinned omowright SHA; computed by release-all.sh, which
                  reads the manifest on a host where bun -e works reliably

  Needs: cargo, bun, node, git, protoc. Honors CARGO_TARGET_DIR. Never uploads
  anything.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Version,
    [Parameter(Mandatory = $true)][string]$OutputDir,
    [string]$ProtocPath = $env:PROTOC,
    [string]$OmowrightCommit = ""
)

# Native exit codes are invisible to $ErrorActionPreference, and cargo writes
# ordinary progress to stderr, so Stop would abort on the first progress line.
$ErrorActionPreference = "Continue"

# Either variable replaces the target rustflags in .cargo/config.toml, even when empty, and
# the executables would then need the VC++ runtime.
foreach ($name in "RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS") {
    if (Test-Path "Env:$name") {
        throw "$name is set. Unset it: it replaces the static C runtime flags in .cargo/config.toml."
    }
}

$Version = $Version -replace '^v', ''
$exe = ".exe"

function Step($name, $block) {
    Write-Log "=== $name"
    & $block
    if ($LASTEXITCODE -ne 0) { throw "$name failed with exit code $LASTEXITCODE" }
}

function Assert-Version($binary) {
    $got = (& $binary --version).Trim()
    if ($got -ne $Version) {
        throw "version mismatch: $binary reports '$got', expected '$Version' (stale CARGO_TARGET_DIR?)"
    }
    Write-Log "    version ok: $got"
}

# PowerShell 5.1 mangles the quotes in `bun -e '...'`, so the commit came back
# empty and git fetch silently fell back to the default branch, checking out a
# tree with no src/index.js. Read the manifest with node from a script file.
function Get-OmowrightCommit($repoRoot) {
    $probe = Join-Path ([System.IO.Path]::GetTempPath()) ("mhc-commit-" + [guid]::NewGuid().ToString("N").Substring(0, 8) + ".mjs")
    $manifestPath = Join-Path $repoRoot "assets/omo-latest/manifest.json"
    if (-not (Test-Path $manifestPath)) {
        throw "manifest not found at $manifestPath (is this script running from inside the repo?)"
    }
    $body = @'
import { readFile } from "node:fs/promises";
const manifest = JSON.parse(await readFile(process.argv[2], "utf8"));
console.log(manifest.browserRuntime.dependency.commit);
'@
    Set-Content -Path $probe -Value $body -Encoding utf8
    try {
        $commit = (& node $probe $manifestPath 2>$null | Out-String).Trim()
    }
    finally {
        Remove-Item $probe -Force -ErrorAction SilentlyContinue
    }
    if ($commit -notmatch '^[0-9a-f]{40}$') {
        throw "could not read browserRuntime.dependency.commit from assets/omo-latest/manifest.json (got '$commit')"
    }
    return $commit
}

$repo = Split-Path -Parent $PSScriptRoot
Set-Location $repo

# Write-Host does not survive `cmd 1>` redirection, so progress goes to a file;
# without it a hung step is indistinguishable from a slow one.
$logPath = Join-Path $repo "release-windows.log"
function Write-Log($message) {
    $line = "[$(Get-Date -Format HH:mm:ss)] $message"
    Write-Host $line
    Add-Content -Path $logPath -Value $line -Encoding utf8
}
Set-Content -Path $logPath -Value "release-windows.ps1 v$Version" -Encoding utf8
if (-not (Test-Path $OutputDir)) { New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null }
$OutputDir = (Resolve-Path $OutputDir).Path

$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repo "target" }
$env:CARGO_TARGET_DIR = $targetDir
$env:MHC_BUILD_VERSION = $Version
$rel = Join-Path $targetDir "release"

if (-not $ProtocPath) {
    $found = Get-Command protoc -ErrorAction SilentlyContinue
    if ($found) { $ProtocPath = $found.Source }
}
if (-not $ProtocPath -or -not (Test-Path $ProtocPath)) {
    throw "protoc not found. Pass -ProtocPath <path to protoc.exe> or set PROTOC."
}
$env:PROTOC = $ProtocPath
$env:PATH = "$env:PATH;" + (Split-Path -Parent $ProtocPath)
Write-Log "protoc: $ProtocPath"

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("mhc-rel-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
New-Item -ItemType Directory -Path $work -Force | Out-Null
try {
    $commit = if ($OmowrightCommit) { $OmowrightCommit } else { Get-OmowrightCommit $repo }
    if ($commit -notmatch '^[0-9a-f]{40}$') { throw "invalid omowright commit '$commit'" }
    Write-Log "omowright: $commit"

    Step "materialize omowright runtime" {
        git init -q "$work/omowright"
        git -C "$work/omowright" fetch -q --depth 1 https://github.com/code-yeongyu/omowright.git $commit
        git -C "$work/omowright" checkout -q FETCH_HEAD
        Push-Location "$work/omowright"
        bun install --frozen-lockfile --ignore-scripts --production 2>&1 | Out-Null
        Pop-Location
        node assets/omo-latest/stage-omowright-runtime.mjs --source "$work/omowright" --target "$work/omowright-runtime"
    }

    # The release build gets its own sccache server: the shared one on the default port is
    # also used by interactive sessions, and a hung instance of it froze a release for an hour.
    # A fresh server on a private port keeps the cache hits without inheriting that state. It
    # never idles out (the idle timer only counts request arrivals) and is stopped in finally.
    $env:SCCACHE_SERVER_PORT = if ($env:MHC_RELEASE_SCCACHE_PORT) { $env:MHC_RELEASE_SCCACHE_PORT } else { '4237' }
    $env:SCCACHE_IDLE_TIMEOUT = '0'
    # Cache keys hold source paths; stripping the checkout root lets hosts and checkouts share them.
    $env:SCCACHE_BASEDIRS = (@($repo, $env:CARGO_HOME, "$env:USERPROFILE\.cargo", $env:USERPROFILE) | Where-Object { $_ }) -join ';'
    $env:SCCACHE_ERROR_LOG = Join-Path (Split-Path -Parent $OutputDir) 'sccache.log'
    # Drive the same sccache build that cargo's rustc-wrapper runs; a different version on
    # PATH would start a server the wrapper cannot talk to.
    $sccache = $null
    $wrapperLine = Get-Content "$env:USERPROFILE\.cargo\config.toml" -ErrorAction SilentlyContinue | Where-Object { $_ -match '^\s*rustc-wrapper\s*=' } | Select-Object -First 1
    if ($wrapperLine -match '=\s*"([^"]+)"' -and (Split-Path -Leaf $Matches[1]) -like 'sccache*') { $sccache = $Matches[1] }
    if ($sccache) {
        & $sccache --stop-server 2>&1 | Out-Null
        & $sccache --start-server 2>&1 | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "sccache --start-server failed on port $env:SCCACHE_SERVER_PORT" }
    }
    Step "build" {
        cargo build --release --locked -p maho-cli -p maho-lsp -p maho-ast-grep -p maho-git-bash -p maho-senpi-desktop-engine --bins
    }
    if ($sccache) {
        & $sccache --show-stats 2>&1 | Select-String -Pattern 'Compile requests executed|Cache hits|Cache misses' | ForEach-Object { Write-Log "    sccache: $($_.Line.Trim())" }
    }
    Assert-Version "$rel/mhc$exe"

    $stageDir = Join-Path $work "dist/mhc-windows-x86_64"
    Step "package" {
        New-Item -ItemType Directory -Path $stageDir -Force | Out-Null
        bun tools/package-native.mjs --binary "$rel/mhc$exe" --launcher-binary "$rel/mhc-launcher$exe" --output $stageDir --mhc-lsp-binary "$rel/mhc-lsp$exe" --ast-grep-binary "$rel/mhc-ast-grep$exe" --git-bash-binary "$rel/mhc-git-bash$exe" --desktop-engine-binary "$rel/senpi-desktop-engine$exe" --omowright-runtime "$work/omowright-runtime"
        bun tools/package-native.mjs --verify-only $stageDir
    }
    # The updater and install.ps1 require one top-level package directory, and the zip
    # format requires '/' separators. Compress-Archive on Windows PowerShell 5.1 gives
    # neither for "$stageDir/*", so archive the directory itself with the system bsdtar.
    $zip = Join-Path $OutputDir "mhc-windows-x86_64.zip"
    if (Test-Path $zip) { Remove-Item -Force $zip }
    & "$env:SystemRoot\System32\tar.exe" -a -cf $zip -C (Split-Path -Parent $stageDir) "mhc-windows-x86_64"
    if ($LASTEXITCODE -ne 0) { throw "tar failed to write $zip (exit $LASTEXITCODE)" }
    $stray = & "$env:SystemRoot\System32\tar.exe" -tf $zip | Where-Object { $_ -notlike "mhc-windows-x86_64/*" }
    if ($stray) { throw "$zip has entries outside mhc-windows-x86_64/: $($stray | Select-Object -First 3)" }
    Write-Log "    wrote mhc-windows-x86_64.zip"
}
finally {
    if ($sccache) { & $sccache --stop-server 2>&1 | Out-Null }
    if (Test-Path $work) { Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue }
}

Get-ChildItem $OutputDir -Filter "mhc-windows-*.zip" | ForEach-Object {
    $hash = (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower()
    "$hash  $($_.Name)" | Out-File -Encoding ascii "$($_.FullName).sha256"
    Write-Log "    $($_.Name) $($_.Length) $hash"
}
Write-Log "wrote release assets for $Version to $OutputDir"
