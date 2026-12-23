# Install mhc on Windows from a GitHub Release.
#
#   irm https://raw.githubusercontent.com/Indosaram/mhc/main/install.ps1 | iex
#
# Layout (install root R = MHC_INSTALL_DIR):
#   R\mhc.exe            stable launcher; PATH points here, and it is replaced only when the
#                        installed package carries a different one
#   R\current.json       {"schemaVersion":1,"current":"<v>","previous":"<v>"|null}
#   R\versions\<v>\      one complete release package (payload mhc.exe, siblings, skills, manifest.json)
#   R\versions\<v>.lock  held shared by running sessions of that version
# A flat install from an older release (R\mhc.exe + R\manifest.json, no versions\) is migrated into
# R\versions\<old>\ and kept as `previous`. Running the installer again repairs a damaged install.
#
# Environment:
#   MHC_VERSION      release tag to install (default: latest), e.g. v2026.10.19
#   MHC_INSTALL_DIR  install root (default: %LOCALAPPDATA%\mhc)
#   MHC_PACKAGE_DIR  install an already extracted release package directory instead of downloading one
#   MHC_NO_PATH_UPDATE=1  leave the user PATH untouched
#   MHC_PATH_REGISTRY_KEY  key below HKEY_CURRENT_USER whose Path value is extended (default: Environment; testing)
#   MHC_INSTALL_BASE_URL  download assets from this URL instead of the GitHub release (testing)
#   MHC_ALLOW_UNSIGNED=1 (or -AllowUnsigned)  allow a release older than the first signed version without .minisig
#   MHC_VERIFY_ATTESTATION=1  also run `gh attestation verify` when gh is installed
param([switch]$AllowUnsigned)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$repo = 'Indosaram/mhc'
# Trusted release signing key (same value as mhc-release.pub); never fetched from the release.
$MhcReleasePubkey = 'RWR4GANxRiLz3QbBlgDTEW7J++qZ1fVmYPhYEN7cAnSsW4IJJ/smaLju'
# Releases from this version on must carry a .minisig.
$FirstSignedVersion = '2026.10.24.1'
$allowUnsigned = $AllowUnsigned.IsPresent -or $env:MHC_ALLOW_UNSIGNED -eq '1'
$version = if ($env:MHC_VERSION) { $env:MHC_VERSION } else { 'latest' }
$installDir = if ($env:MHC_INSTALL_DIR) { $env:MHC_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'mhc' }
$localPackage = $env:MHC_PACKAGE_DIR
$updatePath = $env:MHC_NO_PATH_UPDATE -ne '1'

$arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
if ($arch -ne 'X64') { throw "mhc install: no prebuilt mhc for Windows $arch; build from source: https://github.com/$repo#build-from-source" }
$target = 'windows-x86_64'
$packageName = "mhc-$target"
$asset = "$packageName.zip"
$base = if ($env:MHC_INSTALL_BASE_URL) { $env:MHC_INSTALL_BASE_URL.TrimEnd('/') } elseif ($version -eq 'latest') { "https://github.com/$repo/releases/latest/download" } else { "https://github.com/$repo/releases/download/$version" }

function Get-PayloadVersion([string]$exe) {
    # Windows PowerShell 5.1's `& $exe 2>$null` path drops stdout and hides native stderr, so a
    # failed `--version` is only an empty string. On failure this still returns $null (unknown)
    # and sets $script:PayloadVersionError to "exit <code>; stderr: <trimmed text>".
    $script:PayloadVersionError = $null
    $setVersionError = {
        param($exitCode, $stderr)
        $text = ''
        if ($null -ne $stderr) { $text = ([string]$stderr).Trim() }
        $code = 'n/a'
        if ($null -ne $exitCode -and "$exitCode" -ne '') { $code = [string]$exitCode }
        $script:PayloadVersionError = "exit $code; stderr: $text"
    }
    $readVersionTask = {
        param($task, [int]$timeoutMs)
        if (-not $task.Wait($timeoutMs)) { return $null }
        return [string]$task.Result
    }

    $proc = $null
    try {
        if (-not (Test-Path -LiteralPath $exe)) {
            & $setVersionError 'n/a' 'executable not found'
            return $null
        }

        $workDir = [System.IO.Path]::GetDirectoryName($exe)
        if (-not $workDir) { $workDir = [System.IO.Directory]::GetCurrentDirectory() }

        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.UseShellExecute = $false
        $psi.FileName = $exe
        $psi.Arguments = '--version'
        $psi.RedirectStandardOutput = $true
        $psi.RedirectStandardError = $true
        $psi.CreateNoWindow = $true
        $psi.WorkingDirectory = $workDir

        $proc = New-Object System.Diagnostics.Process
        $proc.StartInfo = $psi
        if (-not $proc.Start()) {
            & $setVersionError 'n/a' 'failed to start process'
            return $null
        }

        # Both reads must start before WaitForExit; a full pipe deadlocks the child.
        $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
        $stderrTask = $proc.StandardError.ReadToEndAsync()
        if (-not $proc.WaitForExit(60000)) {
            try { $proc.Kill() } catch { }
            try { [void]$proc.WaitForExit(5000) } catch { }
            & $setVersionError 'timeout' (& $readVersionTask $stderrTask 5000)
            return $null
        }

        $stdoutText = & $readVersionTask $stdoutTask 15000
        $stderrText = & $readVersionTask $stderrTask 15000
        if ($null -eq $stdoutText -or $null -eq $stderrText) {
            & $setVersionError 'timeout' $stderrText
            return $null
        }

        $code = $proc.ExitCode
        $line = $null
        foreach ($candidate in ($stdoutText -split '\n')) {
            $trimmed = ([string]$candidate).Trim()
            if ($trimmed) {
                $line = $trimmed
                break
            }
        }
        if ($code -ne 0 -or -not $line) {
            & $setVersionError $code $stderrText
            return $null
        }
        $version = $line -replace '^[vV]', ''
        if (-not $version) {
            & $setVersionError $code $stderrText
            return $null
        }
        return $version
    } catch {
        & $setVersionError 'n/a' "$_"
        return $null
    } finally {
        if ($null -ne $proc) {
            try { $proc.Dispose() } catch { }
        }
    }
}

function Test-Signature([string]$archive, [string]$tag) {
    $sigPath = "$archive.minisig"
    $signed = $true
    try {
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset.minisig" -OutFile $sigPath
    } catch {
        $signed = $false
        Remove-Item -Force -ErrorAction SilentlyContinue $sigPath
    }
    if (-not $signed) {
        $required = $true
        $parsed = $null
        $first = [version]$FirstSignedVersion
        # An unresolvable tag is treated as current, i.e. signature required.
        if ($tag -and [version]::TryParse(($tag -replace '^[vV]', ''), [ref]$parsed) -and $parsed -lt $first) { $required = $false }
        if ($required) { throw "mhc install: release $(if ($tag) { $tag } else { 'latest' }) has no signature ($asset.minisig); refusing to install" }
        if (-not $allowUnsigned) { throw "mhc install: release $tag is unsigned; set MHC_ALLOW_UNSIGNED=1 or pass -AllowUnsigned to install it anyway" }
        Write-Host "Warning: $tag is unsigned; installing because unsigned installs were allowed (sha256 verified)."
        return
    }
    if (Get-Command minisign -CommandType Application -ErrorAction SilentlyContinue) {
        & minisign -Vm $archive -P $MhcReleasePubkey | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "mhc install: signature verification failed for $asset" }
        Write-Host 'Signature verified.'
    } else {
        Write-Host 'minisign.exe not found; skipped signature check (sha256 verified). Install minisign for full verification.'
    }
    if ($env:MHC_VERIFY_ATTESTATION -eq '1' -and (Get-Command gh -CommandType Application -ErrorAction SilentlyContinue)) {
        & gh attestation verify $archive --repo $repo
        if ($LASTEXITCODE -ne 0) { throw "mhc install: attestation verification failed for $asset" }
    }
}

function Test-VersionName([string]$name) {
    return ($name -match '^[A-Za-z0-9][A-Za-z0-9._+-]{0,127}$')
}

function Get-RootException($errorRecord) {
    $exception = $errorRecord.Exception
    while ($exception.InnerException) { $exception = $exception.InnerException }
    return $exception
}

# Runs $retryAction again for about 10 seconds while Windows reports access denied, a sharing violation or a lock
# violation: a scanner opens new files for a moment. Every other error, such as an existing target, ends it at once.
# $retryAction sees this function's variables, hence their names.
function Invoke-Retry([string]$retryPath, [scriptblock]$retryAction) {
    $retryDelay = 100
    for ($retryAttempt = 1; ; $retryAttempt++) {
        try {
            & $retryAction
            return
        } catch {
            $retryError = Get-RootException $_
            # HRESULTs of ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION
            if (@(0x80070005, 0x80070020, 0x80070021) -notcontains $retryError.HResult) { throw }
            if ($retryAttempt -ge 10) {
                throw "mhc install: $($retryError.Message); another program (often antivirus) is using $retryPath. Close mhc sessions and run the installer again"
            }
        }
        Start-Sleep -Milliseconds $retryDelay
        $retryDelay = [Math]::Min($retryDelay * 2, 2000)
    }
}

# Renames a file or a directory within the install root; fails when $to exists.
function Move-Path([string]$from, [string]$to) {
    Invoke-Retry $from { [System.IO.Directory]::Move($from, $to) }
}

# $null when there is no pointer that mhc could use. An unusable one is set aside and never restored.
function Read-Pointer([string]$root) {
    $path = Join-Path $root 'current.json'
    if (-not (Test-Path -LiteralPath $path)) { return $null }
    $text = Get-Content -LiteralPath $path -Raw
    $pointer = $null
    try { $pointer = $text | ConvertFrom-Json } catch { }
    if ($pointer -and $pointer.schemaVersion -eq 1 -and (Test-VersionName ([string]$pointer.current)) -and
        ($null -eq $pointer.previous -or (Test-VersionName ([string]$pointer.previous)))) { return $pointer }
    Write-Host "Warning: $path is damaged; replacing it (copy kept as .current.json.bad)."
    Copy-Item -LiteralPath $path -Destination (Join-Path $root '.current.json.bad') -Force
    return $null
}

function Write-PointerFile([string]$path, [string]$current, $previous) {
    $json = if ($previous) { "{`"schemaVersion`":1,`"current`":`"$current`",`"previous`":`"$previous`"}" } else { "{`"schemaVersion`":1,`"current`":`"$current`",`"previous`":null}" }
    [System.IO.File]::WriteAllText($path, "$json`n", (New-Object System.Text.UTF8Encoding($false)))
}

function Publish-Pointer([string]$pointerFile, [string]$pointerPath) {
    if (Test-Path -LiteralPath $pointerPath) {
        Invoke-Retry $pointerPath { [System.IO.File]::Replace($pointerFile, $pointerPath, [NullString]::Value) }
    } else {
        Move-Path $pointerFile $pointerPath
    }
}

# Entries of a flat package in the order they are migrated. mhc.exe and then manifest.json go last: until then they
# mark the root as flat, so a killed migration can be continued. A rollback uses the reverse order.
function Get-FlatEntries([string]$directory) {
    $entries = @(Get-ChildItem -Force -LiteralPath $directory | Where-Object { -not $_.Name.StartsWith('.') -and $_.Name -ne 'versions' -and $_.Name -ne 'current.json' })
    return @($entries | Sort-Object { @('mhc.exe', 'manifest.json').IndexOf($_.Name.ToLowerInvariant()) })
}

function Test-SameFile([string]$left, [string]$right) {
    if (-not (Test-Path -LiteralPath $left -PathType Leaf) -or -not (Test-Path -LiteralPath $right -PathType Leaf)) { return $false }
    return (Get-FileHash -Algorithm SHA256 -LiteralPath $left).Hash -eq (Get-FileHash -Algorithm SHA256 -LiteralPath $right).Hash
}

# True when every file of $package is present and identical in $installedPackage. Files that only the installed one
# has (caches written by its scripts) do not matter.
function Test-SamePackage([string]$package, [string]$installedPackage) {
    foreach ($file in [System.IO.Directory]::GetFiles($package, '*', [System.IO.SearchOption]::AllDirectories)) {
        if (-not (Test-SameFile $file ($installedPackage + $file.Substring($package.Length)))) { return $false }
    }
    return $true
}

# True when the manifest of $package is readable and every file it lists matches.
function Test-PackageIntact([string]$package) {
    $manifestPath = Join-Path $package 'manifest.json'
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) { return $false }
    $text = Get-Content -LiteralPath $manifestPath -Raw
    $manifest = $null
    try { $manifest = $text | ConvertFrom-Json } catch { }
    if (-not $manifest -or $manifest.schemaVersion -ne 1) { return $false }
    $entries = @(@($manifest.executables) + @($manifest.licenses) + @($manifest.schema) + @($manifest.skills.files) + @($manifest.conditionalSkills.files) | Where-Object { $_ })
    if ($entries.Count -eq 0) { return $false }
    foreach ($entry in $entries) {
        $file = Join-Path $package ([string]$entry.path)
        if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { return $false }
        if ((Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash -ne $entry.sha256) { return $false }
    }
    return $true
}

# Appends $directory to the user PATH and returns whether it did. %VARIABLES% in the existing value stay as written.
function Add-UserPath([string]$directory, [string]$keyName) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($keyName)
    try {
        $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
        $raw = ''
        if ($key.GetValueNames() -contains 'Path') {
            $kind = $key.GetValueKind('Path')
            $raw = $key.GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            if ($raw -isnot [string]) { throw "the Path value of HKEY_CURRENT_USER\$keyName is not text" }
        }
        foreach ($entry in ($raw -split ';')) {
            if ([Environment]::ExpandEnvironmentVariables($entry).Trim().TrimEnd('\') -eq $directory.TrimEnd('\')) { return $false }
        }
        $separator = if ($raw -and -not $raw.EndsWith(';')) { ';' } else { '' }
        $key.SetValue('Path', "$raw$separator$directory", $kind)
        return $true
    } finally {
        $key.Close()
    }
}

# Runs one step of a rollback; a failure is reported and the other steps still run.
function Restore-Step([string]$what, [scriptblock]$restoreAction) {
    try { & $restoreAction } catch { Write-Host "Warning: cannot restore $what`: $((Get-RootException $_).Message)" }
}

New-Item -ItemType Directory -Force -Path $installDir | Out-Null
$installDir = (Resolve-Path -LiteralPath $installDir).Path
$launcher = Join-Path $installDir 'mhc.exe'
$updateLock = $null
$versionLock = $null
$work = $null
$oldPointer = $null
$switching = $false
$flat = $null
$flatDir = $null
$pointerSwitching = $false
$launcherOld = $null
$launcherCreated = $false
try {
    # The lock comes before the work directory, so whoever holds it may remove a leftover .install.*.
    try {
        $updateLock = [System.IO.File]::Open((Join-Path $installDir '.update.lock'), [System.IO.FileMode]::OpenOrCreate, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)
    } catch {
        throw 'mhc install: another mhc update or install is running'
    }
    $work = Join-Path $installDir (".install." + [System.IO.Path]::GetRandomFileName())
    New-Item -ItemType Directory -Force -Path $work | Out-Null

    $staged = Join-Path $work $packageName
    if ($localPackage) {
        if (-not (Test-Path -LiteralPath $localPackage -PathType Container)) { throw "mhc install: MHC_PACKAGE_DIR is not a directory: $localPackage" }
        Copy-Item -LiteralPath $localPackage -Destination $staged -Recurse
    } else {
        Write-Host "Downloading $asset ($version)..."
        $response = Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile (Join-Path $work $asset) -PassThru
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset.sha256" -OutFile (Join-Path $work "$asset.sha256")
        $expected = ((Get-Content (Join-Path $work "$asset.sha256") -Raw).Trim() -split '\s+')[0].ToLower()
        $actual = (Get-FileHash -Algorithm SHA256 (Join-Path $work $asset)).Hash.ToLower()
        if ($expected -ne $actual) { throw "mhc install: checksum mismatch for $asset (expected $expected, got $actual)" }
        $tag = $version
        if ($version -eq 'latest') {
            $tag = $null
            $finalUri = $null
            try { $finalUri = [string]$response.BaseResponse.RequestMessage.RequestUri } catch { }
            if (-not $finalUri) { try { $finalUri = [string]$response.BaseResponse.ResponseUri } catch { } }
            if ($finalUri -match '/releases/download/([^/]+)/[^/]+$') { $tag = $Matches[1] }
        }
        Test-Signature (Join-Path $work $asset) $tag
        Expand-Archive -Path (Join-Path $work $asset) -DestinationPath $work -Force
    }
    foreach ($name in @('mhc.exe', 'mhc-launcher.exe', 'manifest.json')) {
        if (-not (Test-Path -LiteralPath (Join-Path $staged $name))) { throw "mhc install: archive does not contain $packageName\$name" }
    }

    $new = Get-PayloadVersion (Join-Path $staged 'mhc.exe')
    if (-not $new -or -not (Test-VersionName $new)) {
        $reason = ''
        if ($script:PayloadVersionError) { $reason = "; $script:PayloadVersionError" }
        throw "mhc install: cannot determine the packaged mhc version (got '$new'$reason)"
    }

    $oldPointer = Read-Pointer $installDir
    $versions = Join-Path $installDir 'versions'
    $pointerPath = Join-Path $installDir 'current.json'
    $pointerOld = Join-Path $work 'current.json.old'
    if ($oldPointer) { Copy-Item -LiteralPath $pointerPath -Destination $pointerOld }
    $interrupted = $null

    # Without a pointer, manifest.json beside mhc.exe marks a flat legacy install. A root that has packages under
    # versions\ but no such manifest only lost its pointer.
    if (-not $oldPointer -and (Test-Path -LiteralPath $launcher)) {
        if (Test-Path -LiteralPath (Join-Path $installDir 'manifest.json')) {
            $found = Get-PayloadVersion $launcher
            # versions\<flat> without a payload is a migration that was interrupted; it is continued.
            if (-not $found -or -not (Test-VersionName $found) -or $found -eq $new -or (Test-Path -LiteralPath (Join-Path $versions "$found\mhc.exe"))) {
                $reason = ''
                if ($script:PayloadVersionError) { $reason = " ($script:PayloadVersionError)" }
                throw "mhc install: cannot safely migrate the existing flat installation$reason; use a separate MHC_INSTALL_DIR"
            }
            $flat = $found
        } elseif (-not (Test-Path -LiteralPath $versions) -or -not (Get-ChildItem -LiteralPath $versions -Directory)) {
            throw "mhc install: $launcher does not belong to an mhc install; use a separate MHC_INSTALL_DIR"
        }
    } elseif (-not $oldPointer -and (Test-Path -LiteralPath (Join-Path $installDir 'manifest.json')) -and (Test-Path -LiteralPath $versions)) {
        # A migration killed before its last move left only the manifest behind.
        $interrupted = Get-ChildItem -LiteralPath $versions -Directory | Where-Object {
            (Test-Path -LiteralPath (Join-Path $_.FullName 'mhc.exe')) -and -not (Test-Path -LiteralPath (Join-Path $_.FullName 'manifest.json'))
        } | Select-Object -First 1
        if ($interrupted) { Move-Path (Join-Path $installDir 'manifest.json') (Join-Path $interrupted.FullName 'manifest.json') }
    }

    New-Item -ItemType Directory -Force -Path $versions | Out-Null
    $destination = Join-Path $versions $new

    # 1. Publish the package as versions\<new>. An identical package is reused and a damaged one is replaced.
    #    Its lock file exists first, so that sessions of users who cannot write here can still share it.
    $versionLockPath = "$destination.lock"
    if (-not (Test-Path -LiteralPath $versionLockPath)) { New-Item -ItemType File -Path $versionLockPath | Out-Null }
    if (-not (Test-Path -LiteralPath $destination)) {
        Move-Path $staged $destination
    } elseif (Test-SamePackage $staged $destination) {
        Write-Host "mhc $new is already installed; reusing it."
    } elseif ((Test-SameFile (Join-Path $staged 'manifest.json') (Join-Path $destination 'manifest.json')) -or -not (Test-PackageIntact $destination)) {
        try {
            $versionLock = [System.IO.File]::Open($versionLockPath, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)
        } catch {
            throw "mhc install: mhc $new is damaged but in use; close all mhc sessions and run this again"
        }
        Write-Host "The installed mhc $new is damaged; replacing it."
        $damaged = Join-Path $installDir (".damaged-$new-" + [System.IO.Path]::GetRandomFileName())
        try {
            Move-Path $destination $damaged
            Move-Path $staged $destination
        } finally {
            if ((Test-Path -LiteralPath $damaged) -and -not (Test-Path -LiteralPath $destination)) {
                Restore-Step $destination { Move-Path $damaged $destination }
            }
            # Sessions of this version may start again.
            $versionLock.Dispose()
        }
    } else {
        throw "mhc install: version $new already exists with different content; published packages are immutable"
    }

    $previous = $null
    if ($oldPointer) {
        $previous = if ($oldPointer.current -ne $new) { [string]$oldPointer.current } elseif ($oldPointer.previous) { [string]$oldPointer.previous } else { $null }
    } elseif ($interrupted) {
        $previous = $interrupted.Name
    }
    $switching = $true

    # 2. Migrate a flat legacy root: every top-level entry of the old package moves into versions\<old>.
    if ($flat) {
        Write-Host "Migrating the existing flat install ($flat) into versions\$flat..."
        $flatDir = Join-Path $versions $flat
        New-Item -ItemType Directory -Force -Path $flatDir | Out-Null
        foreach ($entry in (Get-FlatEntries $installDir)) { Move-Path $entry.FullName (Join-Path $flatDir $entry.Name) }
        $previous = $flat
    }
    if ($previous -eq $new) { $previous = $null }

    # 3. Switch: pointer first, because either launcher can read it. A running launcher can be renamed but not
    #    replaced or deleted, so the old one moves aside.
    $launcherSource = Join-Path $destination 'mhc-launcher.exe'
    $launcherNew = Join-Path $work 'launcher.exe'
    $launcherDiffers = -not (Test-SameFile $launcherSource $launcher)
    if ($launcherDiffers) { Copy-Item -LiteralPath $launcherSource -Destination $launcherNew }
    $pointerNew = Join-Path $work 'current.json.new'
    Write-PointerFile $pointerNew $new $previous
    $pointerSwitching = $true
    Publish-Pointer $pointerNew $pointerPath
    if ($launcherDiffers) {
        if (Test-Path -LiteralPath $launcher) {
            $launcherOld = Join-Path $installDir (".mhc.old-" + [System.IO.Path]::GetRandomFileName() + '.exe')
            Move-Path $launcher $launcherOld
        } else {
            $launcherCreated = $true
        }
        Move-Path $launcherNew $launcher
    }

    $installed = Get-PayloadVersion $launcher
    if ($installed -ne $new) {
        $reason = ''
        if ($script:PayloadVersionError) { $reason = "; $script:PayloadVersionError" }
        throw "mhc install: installed launcher reports '$installed', expected '$new'; the previous state was restored$reason"
    }
    $switching = $false

    # Files a running session still uses stay until a later install or update.
    Get-ChildItem -Force -LiteralPath $installDir | Where-Object { $_.Name -like '.mhc.old-*' -or $_.Name -like '.damaged-*' } |
        Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
} finally {
    if ($switching) {
        Restore-Step $launcher {
            # The file at $launcher is the new one only when the old one stands aside or never existed.
            $launcherAside = $launcherOld -and (Test-Path -LiteralPath $launcherOld)
            if (($launcherAside -or $launcherCreated) -and (Test-Path -LiteralPath $launcher)) {
                Move-Path $launcher (Join-Path $work 'rejected.exe')
            }
            if ($launcherAside) { Move-Path $launcherOld $launcher }
        }
        if ($flatDir -and (Test-Path -LiteralPath $flatDir)) {
            Restore-Step 'the flat install' {
                $flatEntries = @(Get-FlatEntries $flatDir)
                [array]::Reverse($flatEntries)
                foreach ($entry in $flatEntries) { Move-Path $entry.FullName (Join-Path $installDir $entry.Name) }
                Remove-Item -LiteralPath $flatDir
            }
        }
        if ($pointerSwitching) {
            Restore-Step 'current.json' {
                if ($oldPointer) {
                    Publish-Pointer $pointerOld $pointerPath
                } else {
                    Remove-Item -LiteralPath $pointerPath -Force -ErrorAction SilentlyContinue
                }
            }
        }
    }
    if ($work) { Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue }
    if ($updateLock) { $updateLock.Dispose() }
}

if ($updatePath) {
    $pathKey = if ($env:MHC_PATH_REGISTRY_KEY) { $env:MHC_PATH_REGISTRY_KEY } else { 'Environment' }
    try {
        if (Add-UserPath $installDir $pathKey) {
            if ($pathKey -eq 'Environment') {
                # Writing a user variable through .NET tells running programs to reload the environment.
                [Environment]::SetEnvironmentVariable('MHC_INSTALL_BROADCAST', '1', 'User')
                [Environment]::SetEnvironmentVariable('MHC_INSTALL_BROADCAST', $null, 'User')
            }
            Write-Host "Added $installDir to your user PATH (open a new terminal to pick it up)."
        }
    } catch {
        Write-Host "Warning: cannot update your user PATH ($((Get-RootException $_).Message)); add $installDir to it yourself."
    }
}
$env:Path = "$installDir;$env:Path"
Write-Host "Installed mhc $installed to $installDir"
