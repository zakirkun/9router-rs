# Development helper: put the MSVC toolchain + Windows SDK on the environment
# so `cargo` works without a "Developer PowerShell" (and inside sandboxes where
# Visual Studio auto-discovery via vswhere/COM is unavailable).
#
# Usage:  . .\scripts\msvc-env.ps1; cargo build
# Override detection with $env:NINEROUTER_MSVC_DIR / $env:NINEROUTER_WINSDK_VER.

$ErrorActionPreference = "SilentlyContinue"

if (-not $env:NINEROUTER_MSVC_DIR) {
  $candidates = @(
    Get-ChildItem "C:\Program Files\Microsoft Visual Studio\2022\*\VC\Tools\MSVC\*" -Directory
    Get-ChildItem "C:\Program Files (x86)\Microsoft Visual Studio\2019\*\VC\Tools\MSVC\*" -Directory
  ) | Where-Object { Test-Path (Join-Path $_.FullName "bin\Hostx64\x64\link.exe") } | Sort-Object Name -Descending
  if ($candidates) { $env:NINEROUTER_MSVC_DIR = $candidates[0].FullName }
}
$sdkRoot = "C:\Program Files (x86)\Windows Kits\10"
if (-not $env:NINEROUTER_WINSDK_VER) {
  $ver = Get-ChildItem (Join-Path $sdkRoot "Lib") -Directory | Where-Object { Test-Path (Join-Path $_.FullName "um\x64\kernel32.lib") } | Sort-Object Name -Descending | Select-Object -First 1
  if ($ver) { $env:NINEROUTER_WINSDK_VER = $ver.Name }
}

if ($env:NINEROUTER_MSVC_DIR -and $env:NINEROUTER_WINSDK_VER) {
  $msvc = $env:NINEROUTER_MSVC_DIR
  $v = $env:NINEROUTER_WINSDK_VER
  $env:VCINSTALLDIR = (Resolve-Path (Join-Path $msvc "..\..\..")).Path + "\"
  $env:VCToolsInstallDir = $msvc + "\"
  $env:WindowsSdkDir = $sdkRoot + "\"
  $env:WindowsSDKVersion = $v + "\"
  $env:PATH = (Join-Path $msvc "bin\Hostx64\x64") + ";" + (Join-Path $sdkRoot "bin\$v\x64") + ";" + $env:PATH
  $env:LIB = @(
    (Join-Path $msvc "lib\x64"),
    (Join-Path $sdkRoot "Lib\$v\um\x64"),
    (Join-Path $sdkRoot "Lib\$v\ucrt\x64")
  ) -join ";"
  $env:INCLUDE = @(
    (Join-Path $msvc "include"),
    (Join-Path $sdkRoot "Include\$v\ucrt"),
    (Join-Path $sdkRoot "Include\$v\um"),
    (Join-Path $sdkRoot "Include\$v\shared")
  ) -join ";"
} else {
  Write-Warning "MSVC toolchain or Windows SDK not found; cargo will rely on its own discovery."
}
$ErrorActionPreference = "Continue"
