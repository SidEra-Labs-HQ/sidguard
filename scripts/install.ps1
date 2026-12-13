# Installs the latest SidGuard release for the current user.
# Usage: irm https://raw.githubusercontent.com/SidEra-Labs-HQ/sidguard/main/scripts/install.ps1 | iex
$ErrorActionPreference = 'Stop'

$repo = 'SidEra-Labs-HQ/sidguard'
$target = 'x86_64-pc-windows-msvc'
$dir = if ($env:SIDGUARD_INSTALL_DIR) { $env:SIDGUARD_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\sidguard' }
$url = "https://github.com/$repo/releases/latest/download/sidguard-$target.zip"
$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("sidguard-" + [guid]::NewGuid())

New-Item -ItemType Directory -Force -Path $tmp, $dir | Out-Null
try {
    Write-Host "Downloading $url"
    Invoke-WebRequest -Uri $url -OutFile (Join-Path $tmp 'sidguard.zip') -UseBasicParsing
    Expand-Archive -Path (Join-Path $tmp 'sidguard.zip') -DestinationPath $tmp -Force
    Copy-Item (Join-Path $tmp "sidguard-$target\sidguard.exe") (Join-Path $dir 'sidguard.exe') -Force
} finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}

$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if (($userPath -split ';') -notcontains $dir) {
    [Environment]::SetEnvironmentVariable('Path', "$userPath;$dir", 'User')
    Write-Host "Added $dir to your PATH. Open a new terminal to use it."
}
Write-Host "Installed sidguard to $dir\sidguard.exe"
Write-Host "Try it:  cd your-project; sidguard init; sidguard run -- claude"
