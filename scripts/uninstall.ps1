<#
.SYNOPSIS
    Windows uninstaller for 9router.rs (9Router Rust gateway).

.DESCRIPTION
    Removes the optional "9Router Gateway" Scheduled Task, deletes 9router.rs.exe,
    removes its directory from User PATH, and preserves %APPDATA%\9router unless -PurgeData is set.
#>

[CmdletBinding()]
param(
    [string]$InstallDir = $(if ($env:NINEROUTER_INSTALL_DIR) { $env:NINEROUTER_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "9router\bin" }),
    [string]$DataDir = $(if ($env:DATA_DIR) { $env:DATA_DIR } else { Join-Path $env:APPDATA "9router" }),
    [switch]$PurgeData,
    [switch]$DryRun,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

function Write-Info {
    param([string]$Message)
    Write-Host "[9router.rs] $Message"
}

if ($Help) {
    @"
Usage: uninstall.ps1 [OPTIONS]

Uninstall 9router.rs.exe and optional Windows Scheduled Task.
User data (%APPDATA%\9router) is preserved unless -PurgeData is specified.

Parameters:
  -InstallDir <PATH>   Install directory [default: %LOCALAPPDATA%\9router\bin]
  -DataDir <PATH>      Data directory to delete when -PurgeData is set [default: %APPDATA%\9router]
  -PurgeData           Also delete 9Router SQLite database, keys, and config directory
  -DryRun              Print actions without removing files
  -Help                Show this help
"@ | Write-Host
    exit 0
}

# 1. Remove optional Scheduled Task
$taskName = "9Router Gateway"
try {
    $existingTask = Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
    if ($existingTask) {
        if ($DryRun) {
            Write-Info "[dry-run] Would unregister Scheduled Task '$taskName'"
        } else {
            Unregister-ScheduledTask -TaskName $taskName -Confirm:$false
            Write-Info "Removed Scheduled Task '$taskName'"
        }
    }
} catch {
    # ScheduledTasks module unavailable or no permission
}

# 2. Remove binary
$exePath = Join-Path $InstallDir "9router.rs.exe"
if (Test-Path -LiteralPath $exePath) {
    if ($DryRun) {
        Write-Info "[dry-run] Would remove: $exePath"
    } else {
        Remove-Item -LiteralPath $exePath -Force
        Write-Info "Removed: $exePath"
    }
} else {
    Write-Info "Binary not found at $exePath"
}

# 3. Remove InstallDir from User PATH if present
$normDir = $InstallDir.TrimEnd('\')
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if ($userPath) {
    $kept = @()
    $changed = $false
    foreach ($seg in ($userPath -split ';')) {
        if (-not $seg -or $seg.Trim() -eq "") { continue }
        if ($seg.Trim().TrimEnd('\').Equals($normDir, [System.StringComparison]::OrdinalIgnoreCase)) {
            $changed = $true
        } else {
            $kept += $seg
        }
    }
    if ($changed) {
        if ($DryRun) {
            Write-Info "[dry-run] Would remove '$normDir' from User PATH"
        } else {
            [Environment]::SetEnvironmentVariable("Path", ($kept -join ';'), "User")
            Write-Info "Removed '$normDir' from User PATH"
        }
    }
}

# 4. Optionally purge data directory
if ($PurgeData) {
    if (Test-Path -LiteralPath $DataDir) {
        if ($DryRun) {
            Write-Info "[dry-run] Would delete data directory: $DataDir"
        } else {
            Remove-Item -LiteralPath $DataDir -Recurse -Force
            Write-Info "Deleted data directory: $DataDir"
        }
    }
} else {
    Write-Info "Data directory preserved at: $DataDir (pass -PurgeData to delete)"
}

Write-Info "Uninstall complete."
