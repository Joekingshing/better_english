# One-line Windows x86_64 installer for herdr-coach (Companion Daemon + embedded Herdr Mod Pack).
#
# Usage (PowerShell):
#   irm https://raw.githubusercontent.com/Joekingshing/better_english/main/scripts/install.ps1 | iex
#   $env:HERDR_COACH_NO_KEYS = "1"; irm https://raw.githubusercontent.com/Joekingshing/better_english/main/scripts/install.ps1 | iex
#
# Direct invocation (CI / automation):
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/install.ps1 -NoKeys
param(
    [string]$Version = "",
    [string]$InstallDir = "",
    [string]$ReleasesApiUrl = "",
    [switch]$NoKeys,
    [switch]$Keys,
    [switch]$Yes,
    [switch]$SkipPathUpdate
)

# Run inside a child scope so `irm ... | iex` does not pollute caller shell variables.
& {
    $ErrorActionPreference = "Stop"
    $ProgressPreference = "SilentlyContinue"

    # Use throw (not exit) so `irm | iex` reports errors without closing the user's PowerShell window.
    function Fail([string]$Message) {
        throw "herdr-coach installer error: $Message"
    }

    function Normalize-PathEntry([string]$Entry) {
        if ([string]::IsNullOrWhiteSpace($Entry)) {
            return ""
        }
        return $Entry.Trim().Trim('"').Replace('/', '\').TrimEnd('\').ToLowerInvariant()
    }

    function Get-Sha256Hex([string]$FilePath) {
        $stream = [System.IO.File]::OpenRead($FilePath)
        try {
            $sha = [System.Security.Cryptography.SHA256]::Create()
            try {
                $hashBytes = $sha.ComputeHash($stream)
            } finally {
                $sha.Dispose()
            }
            return (-join ($hashBytes | ForEach-Object { $_.ToString("x2") }))
        } finally {
            $stream.Dispose()
        }
    }

    function Find-ExpectedSha256([string]$SumsContent, [string]$AssetName) {
        foreach ($rawLine in ($SumsContent -split "`r?`n")) {
            $line = $rawLine.Trim()
            if ([string]::IsNullOrEmpty($line) -or $line.StartsWith("#")) {
                continue
            }
            if ($line -match '^([0-9a-fA-F]{64})\s+(.+)$') {
                $hash = $Matches[1].ToLowerInvariant()
                $name = $Matches[2].Trim()
                if ($name.StartsWith("*")) {
                    $name = $name.Substring(1)
                }
                if ($name.StartsWith("./")) {
                    $name = $name.Substring(2)
                }
                if ($name -eq $AssetName) {
                    return $hash
                }
            }
        }
        return $null
    }

    function Invoke-DownloadFile([string]$Url, [string]$OutFile, [hashtable]$Headers) {
        $iwrParams = @{
            Uri     = $Url
            OutFile = $OutFile
            Headers = $Headers
        }
        $cmdParams = (Get-Command Invoke-WebRequest).Parameters
        if ($cmdParams.ContainsKey("UseBasicParsing")) {
            $iwrParams["UseBasicParsing"] = $true
        }
        if ($cmdParams.ContainsKey("NoProxy") -and ($Url -match '^http://(127\.0\.0\.1|localhost|\[::1\])(:|/)')) {
            $iwrParams["NoProxy"] = $true
        }
        Invoke-WebRequest @iwrParams | Out-Null
    }

    function Add-UserPathEntry([string]$Dir) {
        $currentUserPath = [Environment]::GetEnvironmentVariable("Path", "User")
        if ($null -eq $currentUserPath) {
            $currentUserPath = ""
        }
        $targetNorm = Normalize-PathEntry $Dir
        $entries = New-Object System.Collections.Generic.List[string]
        $alreadyPresent = $false

        foreach ($entry in ($currentUserPath -split ';')) {
            if ([string]::IsNullOrWhiteSpace($entry)) {
                continue
            }
            if ((Normalize-PathEntry $entry) -eq $targetNorm) {
                $alreadyPresent = $true
            }
            $entries.Add($entry)
        }

        if (-not $alreadyPresent) {
            $entries.Add($Dir)
            $updated = ($entries -join ';')
            [Environment]::SetEnvironmentVariable("Path", $updated, "User")
            Write-Host "Added $Dir to Windows user PATH."
        }

        # Ensure current PowerShell session also resolves herdr-coach immediately.
        $sessionHasDir = $false
        foreach ($entry in ($env:Path -split ';')) {
            if ((Normalize-PathEntry $entry) -eq $targetNorm) {
                $sessionHasDir = $true
                break
            }
        }
        if (-not $sessionHasDir) {
            if ([string]::IsNullOrWhiteSpace($env:Path)) {
                $env:Path = $Dir
            } else {
                $env:Path = "$env:Path;$Dir"
            }
        }
    }

    # Ensure TLS 1.2 on Windows PowerShell 5.1.
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    } catch {
        # Ignore on modern runtimes where SecurityProtocol is managed by the OS.
    }

    $repo = if (-not [string]::IsNullOrWhiteSpace($env:HERDR_COACH_REPO)) {
        $env:HERDR_COACH_REPO
    } else {
        "Joekingshing/better_english"
    }

    $target = if (-not [string]::IsNullOrWhiteSpace($env:HERDR_COACH_TARGET)) {
        $env:HERDR_COACH_TARGET
    } else {
        $arch = if (-not [string]::IsNullOrWhiteSpace($env:PROCESSOR_ARCHITEW6432)) {
            $env:PROCESSOR_ARCHITEW6432
        } else {
            $env:PROCESSOR_ARCHITECTURE
        }
        if ($arch -ne "AMD64" -and $arch -ne "X64") {
            Fail "unsupported Windows architecture '$arch' (v1 supports x86_64 / AMD64 only)."
        }
        "x86_64-pc-windows-msvc"
    }

    $resolvedInstallDir = if (-not [string]::IsNullOrWhiteSpace($InstallDir)) {
        $InstallDir
    } elseif (-not [string]::IsNullOrWhiteSpace($env:HERDR_COACH_INSTALL_DIR)) {
        $env:HERDR_COACH_INSTALL_DIR
    } else {
        if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
            Fail "LOCALAPPDATA environment variable is not set."
        }
        Join-Path (Join-Path $env:LOCALAPPDATA "Programs") "herdr-coach"
    }

    $resolvedVersion = if (-not [string]::IsNullOrWhiteSpace($Version)) {
        $Version
    } elseif (-not [string]::IsNullOrWhiteSpace($env:HERDR_COACH_VERSION)) {
        $env:HERDR_COACH_VERSION
    } else {
        ""
    }

    $apiUrl = if (-not [string]::IsNullOrWhiteSpace($ReleasesApiUrl)) {
        $ReleasesApiUrl
    } elseif (-not [string]::IsNullOrWhiteSpace($env:HERDR_COACH_RELEASES_API_URL)) {
        $env:HERDR_COACH_RELEASES_API_URL
    } elseif (-not [string]::IsNullOrWhiteSpace($resolvedVersion)) {
        $tag = if ($resolvedVersion.StartsWith("v")) { $resolvedVersion } else { "v$resolvedVersion" }
        "https://api.github.com/repos/$repo/releases/tags/$tag"
    } else {
        "https://api.github.com/repos/$repo/releases/latest"
    }

    $headers = @{
        "User-Agent" = "herdr-coach-installer"
        "Accept"     = "application/vnd.github+json"
    }

    $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("herdr-coach-install-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null

    try {
        Write-Host "Fetching herdr-coach release metadata ($target)..."
        $releaseJsonPath = Join-Path $tmpDir "release.json"
        Invoke-DownloadFile -Url $apiUrl -OutFile $releaseJsonPath -Headers $headers
        $release = Get-Content -Raw -Encoding UTF8 -Path $releaseJsonPath | ConvertFrom-Json

        if (-not $release.assets) {
            Fail "release metadata from $apiUrl contained no assets."
        }

        $asset = $null
        $sumsAsset = $null
        foreach ($candidate in $release.assets) {
            $name = [string]$candidate.name
            if ($name -eq "SHA256SUMS") {
                $sumsAsset = $candidate
                continue
            }
            $lower = $name.ToLowerInvariant()
            if ($lower.EndsWith(".sha256") -or $lower.EndsWith(".sig") -or $lower.EndsWith(".asc") -or $lower.EndsWith(".txt") -or $lower.EndsWith(".json")) {
                continue
            }
            if ($name.Contains($target)) {
                if ($lower.EndsWith(".zip")) {
                    $asset = $candidate
                } elseif ($null -eq $asset) {
                    $asset = $candidate
                }
            }
        }

        if ($null -eq $asset) {
            Fail "release $($release.tag_name) does not contain an artifact for target '$target'."
        }
        if ($null -eq $sumsAsset) {
            Fail "release $($release.tag_name) is missing required SHA256SUMS asset."
        }

        $assetName = [string]$asset.name
        $assetPath = Join-Path $tmpDir $assetName
        $sumsPath = Join-Path $tmpDir "SHA256SUMS"

        Write-Host "Downloading $assetName and SHA256SUMS..."
        $dlHeaders = @{ "User-Agent" = "herdr-coach-installer" }
        Invoke-DownloadFile -Url ([string]$sumsAsset.browser_download_url) -OutFile $sumsPath -Headers $dlHeaders
        Invoke-DownloadFile -Url ([string]$asset.browser_download_url) -OutFile $assetPath -Headers $dlHeaders

        $sumsText = Get-Content -Raw -Encoding UTF8 -Path $sumsPath
        $expectedSha = Find-ExpectedSha256 -SumsContent $sumsText -AssetName $assetName
        if ([string]::IsNullOrWhiteSpace($expectedSha)) {
            Fail "SHA256SUMS does not contain a valid checksum entry for '$assetName'."
        }

        $actualSha = Get-Sha256Hex -FilePath $assetPath
        if ($actualSha -ne $expectedSha) {
            Fail "SHA256 checksum mismatch for '$assetName' (expected $expectedSha, got $actualSha)."
        }
        Write-Host "Verified SHA256 checksum for $assetName."

        $stagedBin = $null
        if ($assetName.ToLowerInvariant().EndsWith(".zip")) {
            $extractDir = Join-Path $tmpDir "extract"
            if (Test-Path -LiteralPath $extractDir) {
                Remove-Item -LiteralPath $extractDir -Recurse -Force
            }
            New-Item -ItemType Directory -Force -Path $extractDir | Out-Null
            Add-Type -AssemblyName System.IO.Compression.FileSystem
            [System.IO.Compression.ZipFile]::ExtractToDirectory($assetPath, $extractDir)
            $found = Get-ChildItem -Path $extractDir -Recurse -File -Filter "herdr-coach.exe" | Select-Object -First 1
            if ($null -eq $found) {
                Fail "archive '$assetName' did not contain herdr-coach.exe."
            }
            $stagedBin = $found.FullName
        } else {
            $stagedBin = $assetPath
        }

        New-Item -ItemType Directory -Force -Path $resolvedInstallDir | Out-Null
        $installBin = Join-Path $resolvedInstallDir "herdr-coach.exe"
        $tmpDest = Join-Path $resolvedInstallDir (".herdr-coach-" + $PID + ".tmp.exe")
        $oldBackup = Join-Path $resolvedInstallDir "herdr-coach.exe.old"

        Copy-Item -LiteralPath $stagedBin -Destination $tmpDest -Force
        Remove-Item -LiteralPath $oldBackup -Force -ErrorAction SilentlyContinue
        if (Test-Path -LiteralPath $installBin) {
            Move-Item -LiteralPath $installBin -Destination $oldBackup -Force
        }
        try {
            Move-Item -LiteralPath $tmpDest -Destination $installBin -Force
        } catch {
            if (Test-Path -LiteralPath $oldBackup) {
                Move-Item -LiteralPath $oldBackup -Destination $installBin -Force -ErrorAction SilentlyContinue
            }
            Remove-Item -LiteralPath $tmpDest -Force -ErrorAction SilentlyContinue
            throw
        }
        Remove-Item -LiteralPath $oldBackup -Force -ErrorAction SilentlyContinue

        Write-Host "Installed herdr-coach to $installBin."

        if (-not $SkipPathUpdate -and $env:HERDR_COACH_SKIP_PATH_UPDATE -ne "1") {
            Add-UserPathEntry -Dir $resolvedInstallDir
        }

        $installArgs = New-Object System.Collections.Generic.List[string]
        if ($NoKeys -or $env:HERDR_COACH_NO_KEYS -eq "1") {
            $installArgs.Add("--no-keys")
        } elseif ($Keys) {
            $installArgs.Add("--keys")
        }
        if ($Yes -or $env:HERDR_COACH_YES -eq "1") {
            $installArgs.Add("--yes")
        }
        if (-not [string]::IsNullOrWhiteSpace($env:HERDR_COACH_INSTALL_ARGS)) {
            foreach ($tok in ($env:HERDR_COACH_INSTALL_ARGS -split '\s+')) {
                if (-not [string]::IsNullOrWhiteSpace($tok)) {
                    $installArgs.Add($tok)
                }
            }
        }

        Write-Host ("Running: " + $installBin + " install " + ($installArgs -join " "))
        & $installBin install @installArgs
        if ($LASTEXITCODE -ne 0) {
            Fail "'herdr-coach.exe install' exited with code $LASTEXITCODE."
        }
    } finally {
        Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
