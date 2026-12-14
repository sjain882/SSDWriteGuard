<#
.SYNOPSIS
    Adds SSDWriteGuard to the current user's Windows Startup folder.

.DESCRIPTION
    Creates a Windows shortcut (SSDWriteGuard.lnk) in:
      %AppData%\Microsoft\Windows\Start Menu\Programs\Startup
    so SSDWriteGuard launches silently in the system tray at sign-in (no admin required).

.PARAMETER ExePath
    Path to SSDWriteGuard.exe. Defaults to <repo>\target\release\SSDWriteGuard.exe.

.PARAMETER Build
    Runs `cargo build --release` before creating the startup shortcut.

.PARAMETER StartNow
    Launches SSDWriteGuard.exe immediately after creating the startup shortcut.

.EXAMPLE
    .\scripts\install-startup.ps1
.EXAMPLE
    .\scripts\install-startup.ps1 -Build -StartNow
#>
[CmdletBinding()]
param(
    [string]$ExePath,
    [switch]$Build,
    [switch]$StartNow
)

$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent $PSScriptRoot

if ($Build) {
    Write-Host 'Building SSDWriteGuard (release)...' -ForegroundColor Cyan
    Push-Location $repoRoot
    try {
        & cargo build --release
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

if (-not $ExePath) {
    $candidates = @(
        (Join-Path $repoRoot 'target\release\SSDWriteGuard.exe'),
        (Join-Path $PSScriptRoot 'SSDWriteGuard.exe')
    )
    $ExePath = $candidates | Where-Object { Test-Path $_ } | Select-Object -First 1
}

if (-not $ExePath -or -not (Test-Path $ExePath)) {
    Write-Error "Could not find SSDWriteGuard.exe. Run 'cargo build --release' first (or pass -Build or -ExePath <path>)."
    exit 1
}

$resolvedExe = (Resolve-Path $ExePath).Path
$startupDir = [Environment]::GetFolderPath('Startup')
$shortcutPath = Join-Path $startupDir 'SSDWriteGuard.lnk'

$wsh = New-Object -ComObject WScript.Shell
$shortcut = $wsh.CreateShortcut($shortcutPath)
$shortcut.TargetPath = $resolvedExe
$shortcut.WorkingDirectory = Split-Path -Parent $resolvedExe
$shortcut.Description = 'SSDWriteGuard - Physical Drive & Per-Process Write Monitor'
$shortcut.Save()

Write-Host "Startup shortcut created:" -ForegroundColor Green
Write-Host "  Shortcut : $shortcutPath"
Write-Host "  Target   : $resolvedExe"

if ($StartNow) {
    $running = Get-Process -Name 'SSDWriteGuard' -ErrorAction SilentlyContinue
    if ($running) {
        Write-Host 'SSDWriteGuard is already running in the system tray.' -ForegroundColor Yellow
    } else {
        Start-Process -FilePath $resolvedExe
        Write-Host 'SSDWriteGuard launched in the system tray.' -ForegroundColor Green
    }
}
