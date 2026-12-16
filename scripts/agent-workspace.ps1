# Create (or refresh) an isolated working copy of the crate for a parallel
# porting agent: work/<name>/ (git-ignored). Builds there use their own
# target directory so agents never block each other or break each other's
# compilation. The reference checkout is shared read-only via
# $env:NINEROUTER_REFERENCE_DIR.
#
# Usage: powershell -File scripts\agent-workspace.ps1 <name>
param([Parameter(Mandatory = $true)][string]$Name)

$root = Split-Path -Parent $PSScriptRoot
$dest = Join-Path $root "work\$Name"
New-Item -ItemType Directory -Force $dest | Out-Null

foreach ($item in @("Cargo.toml", "Cargo.lock", "AGENTS.md", "IMPLEMENTATION_PLAN.md", "MIGRATION_AUDIT.md")) {
  $src = Join-Path $root $item
  if (Test-Path $src) { Copy-Item $src (Join-Path $dest $item) -Force }
}
foreach ($dir in @("src", "assets", "scripts", "tests", "ui")) {
  $src = Join-Path $root $dir
  if (Test-Path $src) {
    robocopy $src (Join-Path $dest $dir) /E /NFL /NDL /NJH /NJS /NP | Out-Null
  }
}
Write-Output "workspace ready: $dest"
Write-Output "set: `$env:NINEROUTER_REFERENCE_DIR = '$(Join-Path $root '_reference_9router')'"
