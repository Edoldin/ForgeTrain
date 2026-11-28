# Package a built Windows binary into dist\forgetrain-<name>.zip
# Usage: scripts\package.ps1 -Target x86_64-pc-windows-msvc -Name windows-x86_64
param([Parameter(Mandatory)][string]$Target, [Parameter(Mandatory)][string]$Name)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$bin = Join-Path $root "target\$Target\release\forgetrain.exe"
if (-not (Test-Path $bin)) { throw "missing $bin; run cargo build --release --target $Target" }
$dist = Join-Path $root 'dist'
$stage = Join-Path $dist "forgetrain-$Name"
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path (Join-Path $stage 'skill') | Out-Null
Copy-Item $bin $stage
foreach ($f in 'README.md', 'LICENSE', 'ForgeTrain.toml.example', 'scripts\install.ps1') { Copy-Item (Join-Path $root $f) $stage }
Copy-Item (Join-Path $root 'skills\forgetrain\SKILL.md') (Join-Path $stage 'skill')
New-Item -ItemType Directory -Force -Path (Join-Path $stage 'docs'), (Join-Path $stage 'examples') | Out-Null
Copy-Item (Join-Path $root 'docs\connectors.md') (Join-Path $stage 'docs')
Copy-Item -Recurse (Join-Path $root 'examples\connectors') (Join-Path $stage 'examples')
$zip = Join-Path $dist "forgetrain-$Name.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip
Remove-Item -Recurse -Force $stage
Write-Output $zip
