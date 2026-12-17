<#
.SYNOPSIS
    Cross-platform Windows installer for 9router.rs (9Router Rust gateway) supporting x64 & ARM64.

.DESCRIPTION
    Downloads the matching Windows release archive from GitHub Releases, verifies its SHA-256
    checksum against SHA256SUMS.txt, installs 9router.rs.exe into %LOCALAPPDATA%\9router\bin
    (no admin required), updates User PATH, and optionally registers a logon Scheduled Task.

.EXAMPLE
    irm https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.ps1 | iex

.EXAMPLE
    .\scripts\install.ps1 -Version v0.6.3 -InstallDir "$env:LOCALAPPDATA\9router\bin" -RegisterTask
#>

[CmdletBinding()]
param(
    [string]$Version = $(if ($env:NINEROUTER_VERSION) { $env:NINEROUTER_VERSION } else { "latest" }),
    [string]$InstallDir = $(if ($env:NINEROUTER_INSTALL_DIR) { $env:NINEROUTER_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "9router\bin" }),
    [string]$Target = $(if ($env:NINEROUTER_TARGET) { $env:NINEROUTER_TARGET } else { "" }),
    [string]$Repo = $(if ($env:NINEROUTER_REPO) { $env:NINEROUTER_REPO } else { "zakirkun/9router-rs" }),
    [string]$Archive = "",
    [string]$ChecksumFile = "",
    [switch]$RegisterTask,
    [switch]$NoModifyPath,
    [switch]$NoVerify,
    [switch]$DryRun,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

$BinName = "9router.rs"
$ExeName = "$BinName.exe"

function Write-Info {
    param([string]$Message)
    Write-Host "[9router.rs] $Message"
}

function Write-WarnMsg {
    param([string]$Message)
    Write-Warning "[9router.rs] $Message"
}

function Show-Usage {
    @"
Usage: install.ps1 [OPTIONS]

Cross-platform Windows installer for 9router.rs (x64 & ARM64).

Parameters:
  -Version <VER>         Release tag to install (e.g. v0.6.3 or latest) [default: latest]
  -InstallDir <PATH>     Install directory [default: %LOCALAPPDATA%\9router\bin]
  -Target <TRIPLE>       Override target triple (x86_64-pc-windows-msvc | aarch64-pc-windows-msvc)
  -Repo <OWNER/REPO>     GitHub repository [default: zakirkun/9router-rs]
  -Archive <FILE>        Install from a local .zip archive (offline/air-gapped)
  -ChecksumFile <FILE>   Local SHA256SUMS.txt to verify -Archive against
  -RegisterTask          Register a Windows Scheduled Task to start 9router.rs at logon
  -NoModifyPath          Do not modify User PATH environment variable
  -NoVerify              Skip SHA-256 verification (not recommended)
  -DryRun                Resolve device/target/URL and print plan without installing
  -Help                  Show this help
"@ | Write-Host
}

if ($Help) {
    Show-Usage
    exit 0
}

# Ensure TLS 1.2+ on Windows PowerShell 5.1
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
    # PowerShell Core / modern .NET handles TLS negotiation automatically
}

function Get-HttpHeaders {
    $headers = @{ "User-Agent" = "ninerouter-installer" }
    if ($env:GITHUB_TOKEN) {
        $headers["Authorization"] = "Bearer $($env:GITHUB_TOKEN)"
    }
    return $headers
}

function Resolve-WindowsTarget {
    param([string]$Override)
    if ($Override) {
        return $Override
    }

    $osArch = $null
    try {
        $osArch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    } catch {
        $osArch = $null
    }

    if (-not $osArch) {
        $osArch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    }

    switch ($osArch.ToUpperInvariant()) {
        "ARM64" { return "aarch64-pc-windows-msvc" }
        "X64"   { return "x86_64-pc-windows-msvc" }
        "AMD64" { return "x86_64-pc-windows-msvc" }
        default {
            throw "Unsupported Windows architecture '$osArch'. Supported: x64 (x86_64-pc-windows-msvc) and ARM64 (aarch64-pc-windows-msvc)."
        }
    }
}

function Resolve-LatestTag {
    param([string]$Repository)
    $headers = Get-HttpHeaders

    # 1. Try /releases/latest redirect (avoids GitHub API rate limits)
    try {
        $req = [System.Net.HttpWebRequest]::Create("https://github.com/$Repository/releases/latest")
        $req.Method = "HEAD"
        $req.UserAgent = "ninerouter-installer"
        $req.AllowAutoRedirect = $true
        $resp = $req.GetResponse()
        $finalUri = $resp.ResponseUri.AbsoluteUri
        $resp.Close()
        if ($finalUri -match '/releases/tag/([^/?#]+)') {
            return $Matches[1]
        }
    } catch {
        # Fallback to GitHub Releases API below
    }

    # 2. Fallback to GitHub Releases API
    $apiUrl = "https://api.github.com/repos/$Repository/releases/latest"
    $release = Invoke-RestMethod -Uri $apiUrl -Headers $headers -UseBasicParsing
    if (-not $release.tag_name) {
        throw "Could not determine latest release tag from $apiUrl. Pass -Version vX.Y.Z explicitly."
    }
    return [string]$release.tag_name
}

function Invoke-DownloadFile {
    param(
        [string]$Url,
        [string]$Destination
    )
    $headers = Get-HttpHeaders
    $params = @{
        Uri             = $Url
        OutFile         = $Destination
        Headers         = $headers
        UseBasicParsing = $true
    }
    Invoke-WebRequest @params
}

function Test-ArchiveChecksum {
    param(
        [string]$ArchivePath,
        [string]$ArchiveName,
        [string]$SumsPath
    )
    $expected = $null
    foreach ($line in (Get-Content -Path $SumsPath)) {
        $trimmed = $line.Trim()
        if (-not $trimmed) { continue }
        if ($trimmed -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
            $hashCandidate = $Matches[1].ToLowerInvariant()
            $fileCandidate = $Matches[2].Trim()
            if ($fileCandidate -eq $ArchiveName) {
                $expected = $hashCandidate
                break
            }
        }
    }
    if (-not $expected) {
        throw "Checksum entry for '$ArchiveName' not found in '$SumsPath'."
    }
    $actual = (Get-FileHash -Algorithm SHA256 -Path $ArchivePath).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        throw "SHA-256 mismatch for '$ArchiveName'! expected=$expected actual=$actual"
    }
    Write-Info "SHA-256 verified ($actual)"
}

function Add-ToUserPath {
    param([string]$Dir)
    $normDir = $Dir.TrimEnd('\')
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if (-not $userPath) { $userPath = "" }

    $segments = @($userPath -split ';' | Where-Object { $_ -and $_.Trim() -ne "" })
    $alreadyPresent = $false
    foreach ($seg in $segments) {
        if ($seg.Trim().TrimEnd('\').Equals($normDir, [System.StringComparison]::OrdinalIgnoreCase)) {
            $alreadyPresent = $true
            break
        }
    }

    if (-not $alreadyPresent) {
        $newUserPath = if ($segments.Count -gt 0) { ($segments + $normDir) -join ';' } else { $normDir }
        [Environment]::SetEnvironmentVariable("Path", $newUserPath, "User")
        Write-Info "Added '$normDir' to User PATH"
    }

    $sessionSegments = @($env:PATH -split ';' | Where-Object { $_ -and $_.Trim() -ne "" })
    $inSession = $false
    foreach ($seg in $sessionSegments) {
        if ($seg.Trim().TrimEnd('\').Equals($normDir, [System.StringComparison]::OrdinalIgnoreCase)) {
            $inSession = $true
            break
        }
    }
    if (-not $inSession) {
        $env:PATH = "$normDir;$env:PATH"
    }
}

function Register-StartupTask {
    param([string]$ExePath)
    $taskName = "9Router Gateway"
    $action = New-ScheduledTaskAction -Execute $ExePath -Argument "--host 127.0.0.1 --port 20128"
    $trigger = New-ScheduledTaskTrigger -AtLogOn
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1)
    Register-ScheduledTask -TaskName $taskName -Action $action -Trigger $trigger -Settings $settings -Description "9Router AI Routing Gateway (Rust)" -Force | Out-Null
    Write-Info "Registered Windows logon Scheduled Task '$taskName'"
}

$resolvedTarget = Resolve-WindowsTarget -Override $Target
$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("ninerouter-install-" + [Guid]::NewGuid().ToString("N"))

try {
    if ($Archive) {
        if (-not (Test-Path -LiteralPath $Archive)) {
            throw "Local archive not found: $Archive"
        }
        $archivePath = (Resolve-Path -LiteralPath $Archive).Path
        $archiveName = Split-Path -Leaf $archivePath
        $tag = $Version
        $downloadUrl = "file://$archivePath"
        $checksumUrl = ""
    } else {
        if ($Version -eq "latest") {
            $tag = Resolve-LatestTag -Repository $Repo
        } elseif ($Version.StartsWith("v")) {
            $tag = $Version
        } else {
            $tag = "v$Version"
        }
        $archiveName = "$BinName-$tag-$resolvedTarget.zip"
        $downloadUrl = "https://github.com/$Repo/releases/download/$tag/$archiveName"
        $checksumUrl = "https://github.com/$Repo/releases/download/$tag/SHA256SUMS.txt"
        $archivePath = Join-Path $tmpDir $archiveName
    }

    Write-Info "Target:      $resolvedTarget"
    Write-Info "Version:     $tag"
    Write-Info "Install dir: $InstallDir"
    Write-Info "Source:      $downloadUrl"

    if ($DryRun) {
        Write-Info "Dry run complete (no files written)."
        exit 0
    }

    New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null

    if (-not $Archive) {
        Write-Info "Downloading $archiveName..."
        Invoke-DownloadFile -Url $downloadUrl -Destination $archivePath

        if (-not $NoVerify) {
            $sumsPath = Join-Path $tmpDir "SHA256SUMS.txt"
            Write-Info "Downloading SHA256SUMS.txt..."
            Invoke-DownloadFile -Url $checksumUrl -Destination $sumsPath
            Test-ArchiveChecksum -ArchivePath $archivePath -ArchiveName $archiveName -SumsPath $sumsPath
        }
    } elseif ((-not $NoVerify) -and $ChecksumFile) {
        Test-ArchiveChecksum -ArchivePath $archivePath -ArchiveName $archiveName -SumsPath $ChecksumFile
    }

    $extractDir = Join-Path $tmpDir "extract"
    Expand-Archive -LiteralPath $archivePath -DestinationPath $extractDir -Force

    $extractedExe = Get-ChildItem -Path $extractDir -Filter $ExeName -Recurse -File | Select-Object -First 1
    if (-not $extractedExe) {
        throw "Binary '$ExeName' not found inside '$archiveName'."
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $finalExe = Join-Path $InstallDir $ExeName

    if (Test-Path -LiteralPath $finalExe) {
        $backupExe = "$finalExe.old"
        if (Test-Path -LiteralPath $backupExe) {
            Remove-Item -LiteralPath $backupExe -Force -ErrorAction SilentlyContinue
        }
        try {
            Move-Item -LiteralPath $finalExe -Destination $backupExe -Force
        } catch {
            throw "Could not replace running '$finalExe'. Stop running 9router.rs instances and retry."
        }
        Copy-Item -LiteralPath $extractedExe.FullName -Destination $finalExe -Force
        Remove-Item -LiteralPath $backupExe -Force -ErrorAction SilentlyContinue
    } else {
        Copy-Item -LiteralPath $extractedExe.FullName -Destination $finalExe -Force
    }

    Write-Info "Installed $finalExe"

    if (-not $NoModifyPath) {
        Add-ToUserPath -Dir $InstallDir
    } else {
        Write-Info "Skipping PATH modification (-NoModifyPath)."
    }

    if ($RegisterTask) {
        Register-StartupTask -ExePath $finalExe
    }

    try {
        $verOut = & $finalExe --version 2>&1
        if ($LASTEXITCODE -eq 0) {
            Write-Info "Verified: $verOut"
        }
    } catch {
        Write-WarnMsg "Could not execute '$finalExe --version' (architecture mismatch or policy restriction)."
    }

    Write-Info "Done! Open a new terminal (or use the current one) and run:"
    Write-Info "  $BinName --host 127.0.0.1 --port 20128"
} finally {
    if (Test-Path -LiteralPath $tmpDir) {
        Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
