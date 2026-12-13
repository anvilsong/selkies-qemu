#Requires -RunAsAdministrator
[CmdletBinding()]
param(
    [string]$InstallDir = "$env:ProgramFiles\SelkiesWinCapture",
    [string]$TaskName = "SelkiesWinCapture",
    [switch]$PurgeLogs
)

Set-StrictMode -Version 2.0
$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($InstallDir) -or [string]::IsNullOrWhiteSpace($TaskName)) {
    throw "InstallDir and TaskName must not be empty."
}

$fullInstallDir = [IO.Path]::GetFullPath($InstallDir).TrimEnd('\')
if ([string]::Equals($fullInstallDir, [IO.Path]::GetPathRoot($fullInstallDir).TrimEnd('\'),
    [StringComparison]::OrdinalIgnoreCase)) {
    throw "Refusing to remove a filesystem root."
}

$task = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
if ($null -ne $task) {
    Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
    Write-Host "Removed scheduled task: $TaskName"
} else {
    Write-Host "Scheduled task already absent: $TaskName"
}

Get-Process -Name "SelkiesWinCapture" -ErrorAction SilentlyContinue | ForEach-Object {
    Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
}

if (Test-Path -LiteralPath $fullInstallDir) {
    Remove-Item -LiteralPath $fullInstallDir -Recurse -Force
    Write-Host "Removed install directory: $fullInstallDir"
} else {
    Write-Host "Install directory already absent: $fullInstallDir"
}

if ($PurgeLogs) {
    $logDirectory = Join-Path $env:ProgramData "SelkiesWinCapture"
    if (Test-Path -LiteralPath $logDirectory) {
        Remove-Item -LiteralPath $logDirectory -Recurse -Force
        Write-Host "Removed log directory: $logDirectory"
    } else {
        Write-Host "Log directory already absent: $logDirectory"
    }
}

exit 0
