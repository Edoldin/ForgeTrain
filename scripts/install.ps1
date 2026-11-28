# ForgeTrain installer for Windows (PowerShell 5.1+). No administrator rights needed.
#   irm https://github.com/Edoldin/ForgeTrain/releases/latest/download/install.ps1 | iex
# Options (environment variables):
#   $env:FORGETRAIN_VERSION = 'v0.1.0'       install a specific release (default: latest)
#   $env:FORGETRAIN_INSTALL_DIR = 'C:\tools' install directory (default: %LOCALAPPDATA%\Programs\ForgeTrain)
#   $env:FORGETRAIN_DOWNLOAD_BASE = 'URL'    download from a mirror instead of GitHub Releases
#   $env:FORGETRAIN_NO_MODIFY_PATH = '1'     do not add the install directory to the user PATH
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$Repo = 'Edoldin/ForgeTrain'
$Asset = 'forgetrain-windows-x86_64'
$Version = if ($env:FORGETRAIN_VERSION) { $env:FORGETRAIN_VERSION } else { 'latest' }
$Dest = if ($env:FORGETRAIN_INSTALL_DIR) { $env:FORGETRAIN_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\ForgeTrain' }

if (-not [Environment]::Is64BitOperatingSystem) { throw 'ForgeTrain requires 64-bit Windows.' }

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("forgetrain-" + [Guid]::NewGuid())
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
try {
    # Running from an extracted release archive: install the bundled binary.
    $src = $null
    if ($PSScriptRoot -and (Test-Path (Join-Path $PSScriptRoot 'forgetrain.exe'))) {
        $src = Join-Path $PSScriptRoot 'forgetrain.exe'
    } else {
        $base = if ($env:FORGETRAIN_DOWNLOAD_BASE) { $env:FORGETRAIN_DOWNLOAD_BASE } elseif ($Version -eq 'latest') { "https://github.com/$Repo/releases/latest/download" } else { "https://github.com/$Repo/releases/download/$Version" }
        Write-Host "Downloading $Asset ($Version)..."
        $zip = Join-Path $tmp "$Asset.zip"
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$Asset.zip" -OutFile $zip
        try {
            $sums = (Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS").Content
            if ($sums -is [byte[]]) { $sums = [Text.Encoding]::UTF8.GetString($sums) }
            $line = ($sums -split "`n") | Where-Object { $_ -match "\s\*?$Asset\.zip\s*$" } | Select-Object -First 1
            if ($line) {
                $expected = ($line -split '\s+')[0].ToLower()
                $actual = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLower()
                if ($expected -ne $actual) { throw "checksum mismatch for $Asset.zip" }
                Write-Host 'Checksum verified.'
            }
        } catch [System.Net.WebException] { Write-Host 'warning: SHA256SUMS not available, skipping verification.' }
        Expand-Archive -Path $zip -DestinationPath (Join-Path $tmp 'x') -Force
        $src = Join-Path $tmp 'x\forgetrain.exe'
    }

    New-Item -ItemType Directory -Force -Path $Dest | Out-Null
    $target = Join-Path $Dest 'forgetrain.exe'
    if (Test-Path $target) {
        # A running server keeps the exe locked; renaming it is allowed.
        $old = "$target.old"
        if (Test-Path $old) { Remove-Item -Force $old -ErrorAction SilentlyContinue }
        Rename-Item -Path $target -NewName 'forgetrain.exe.old' -ErrorAction SilentlyContinue
    }
    Copy-Item -Force $src $target
    $ver = & $target --version
    Write-Host "Installed $ver to $target"

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ($env:FORGETRAIN_NO_MODIFY_PATH) {
        Write-Host "Skipping PATH update (FORGETRAIN_NO_MODIFY_PATH is set)."
    } elseif (-not (($userPath -split ';') -contains $Dest)) {
        $newPath = if ([string]::IsNullOrEmpty($userPath)) { $Dest } else { "$userPath;$Dest" }
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
        Write-Host "Added $Dest to your user PATH (open a new terminal to use it)."
    }
    if (-not (($env:Path -split ';') -contains $Dest)) { $env:Path = "$env:Path;$Dest" }

    if (-not (Get-Command git -ErrorAction SilentlyContinue)) { Write-Host 'warning: git is required: https://git-scm.com/download/win' }
    if (-not (Get-Command claude -ErrorAction SilentlyContinue) -and -not (Get-Command codex -ErrorAction SilentlyContinue)) {
        Write-Host "note: install an agent CLI, e.g. 'npm install -g @anthropic-ai/claude-code' (or Codex)."
    }
    Write-Host ''
    Write-Host 'Get started inside a git repository:'
    Write-Host '  forgetrain init; forgetrain doctor'
    Write-Host '  forgetrain serve --detach; forgetrain open'
} finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
