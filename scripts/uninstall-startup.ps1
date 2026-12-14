<#
.SYNOPSIS
    Removes SSDWriteGuard from the current user's Windows Startup folder.

.PARAMETER StopRunning
    Also stops any currently running SSDWriteGuard.exe process.

.EXAMPLE
    .\scripts\uninstall-startup.ps1
.EXAMPLE
    .\scripts\uninstall-startup.ps1 -StopRunning
#>
[CmdletBinding()]
param(
    [switch]$StopRunning
)

$ErrorActionPreference = 'Stop'

$startupDir = [Environment]::GetFolderPath('Startup')
$shortcutPath = Join-Path $startupDir 'SSDWriteGuard.lnk'

if (Test-Path $shortcutPath) {
    Remove-Item -Path $shortcutPath -Force
    Write-Host "Removed startup shortcut: $shortcutPath" -ForegroundColor Green
} else {
    Write-Host "No startup shortcut found at: $shortcutPath" -ForegroundColor Yellow
}

if ($StopRunning) {
    $procs = Get-Process -Name 'SSDWriteGuard' -ErrorAction SilentlyContinue
    if ($procs) {
        $procs | Stop-Process -Force
        Write-Host 'Stopped running SSDWriteGuard process(es).' -ForegroundColor Green
    } else {
        Write-Host 'SSDWriteGuard is not currently running.' -ForegroundColor Yellow
    }
}
