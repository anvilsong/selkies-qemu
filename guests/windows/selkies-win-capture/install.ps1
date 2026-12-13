#Requires -RunAsAdministrator
[CmdletBinding()]
param(
    [string]$InstallDir = "$env:ProgramFiles\SelkiesWinCapture",
    [ValidateSet("ivshmem", "tcp")]
    [string]$Mode = "ivshmem",
    [string]$SidecarHost,
    [ValidateRange(1, 65535)]
    [int]$Port = 19120,
    [ValidateRange(1, 240)]
    [int]$Fps = 120,
    [string]$Output = "auto",
    [string]$TaskName = "SelkiesWinCapture",
    [string]$LogFile = "$env:ProgramData\SelkiesWinCapture\capture.log",
    [switch]$SkipStart
)

Set-StrictMode -Version 2.0
$ErrorActionPreference = "Stop"

if ($Mode -eq "tcp" -and [string]::IsNullOrWhiteSpace($SidecarHost)) {
    throw "-SidecarHost is required when -Mode is tcp."
}
if ([string]::IsNullOrWhiteSpace($InstallDir) -or [string]::IsNullOrWhiteSpace($TaskName) -or
    [string]::IsNullOrWhiteSpace($LogFile) -or [string]::IsNullOrWhiteSpace($Output)) {
    throw "InstallDir, TaskName, LogFile, and Output must not be empty."
}

$fullInstallDir = [IO.Path]::GetFullPath($InstallDir)
$fullLogFile = [IO.Path]::GetFullPath($LogFile)
$exePath = Join-Path $fullInstallDir "SelkiesWinCapture.exe"
$prebuiltExe = Join-Path $PSScriptRoot "SelkiesWinCapture.exe"
$sourceFile = Join-Path $PSScriptRoot "SelkiesWinCapture.cs"
$compiler = "$env:WINDIR\Microsoft.NET\Framework64\v4.0.30319\csc.exe"

if (-not (Test-Path -LiteralPath $prebuiltExe -PathType Leaf) -and
    -not (Test-Path -LiteralPath $sourceFile -PathType Leaf)) {
    throw "Place SelkiesWinCapture.exe or SelkiesWinCapture.cs beside install.ps1."
}
if (-not (Test-Path -LiteralPath $prebuiltExe -PathType Leaf) -and
    -not (Test-Path -LiteralPath $compiler -PathType Leaf)) {
    throw "The in-box .NET Framework 4.x compiler was not found at $compiler."
}

New-Item -ItemType Directory -Path $fullInstallDir -Force | Out-Null
$logDirectory = Split-Path -Parent $fullLogFile
if (-not [string]::IsNullOrEmpty($logDirectory)) {
    New-Item -ItemType Directory -Path $logDirectory -Force | Out-Null
}

$existingTask = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
if ($null -ne $existingTask) {
    Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
}
Get-Process -Name "SelkiesWinCapture" -ErrorAction SilentlyContinue | ForEach-Object {
    Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
}

if (Test-Path -LiteralPath $prebuiltExe -PathType Leaf) {
    if (-not [string]::Equals([IO.Path]::GetFullPath($prebuiltExe), $exePath,
        [StringComparison]::OrdinalIgnoreCase)) {
        Copy-Item -LiteralPath $prebuiltExe -Destination $exePath -Force
    }
    Write-Host "Installed prebuilt executable: $exePath"
} else {
    $temporaryExe = Join-Path $fullInstallDir "SelkiesWinCapture.exe.new"
    try {
        & $compiler /nologo /langversion:5 /target:exe /optimize+ /unsafe+ /platform:x64 /warnaserror+ `
            "/out:$temporaryExe" $sourceFile
        if ($LASTEXITCODE -ne 0) {
            throw "Compilation failed with exit code $LASTEXITCODE."
        }
        Move-Item -LiteralPath $temporaryExe -Destination $exePath -Force
    } finally {
        if (Test-Path -LiteralPath $temporaryExe) {
            Remove-Item -LiteralPath $temporaryExe -Force
        }
    }
    Write-Host "Compiled and installed executable: $exePath"
}

$checkArguments = @("--check")
if ($Mode -eq "ivshmem") {
    $checkArguments += "--ivshmem"
}
if (-not [string]::IsNullOrWhiteSpace($SidecarHost)) {
    $checkArguments += @("--host", $SidecarHost, "--port", [string]$Port)
}
& $exePath @checkArguments
if ($LASTEXITCODE -ne 0) {
    throw "Preflight failed with exit code $LASTEXITCODE; the scheduled task was not changed."
}

$captureArguments = @(
    "--fps", [string]$Fps,
    "--output", $Output,
    "--log-file", $fullLogFile
)
if ($Mode -eq "ivshmem") {
    $captureArguments += "--ivshmem"
}
if (-not [string]::IsNullOrWhiteSpace($SidecarHost)) {
    $captureArguments += @("--host", $SidecarHost, "--port", [string]$Port)
}

$command = "& '" + $exePath.Replace("'", "''") + "'"
foreach ($argument in $captureArguments) {
    $command += " '" + ([string]$argument).Replace("'", "''") + "'"
}
$command += "; exit `$LASTEXITCODE"
$encodedCommand = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($command))
$powershellExe = Join-Path $env:SystemRoot "System32\WindowsPowerShell\v1.0\powershell.exe"
$action = New-ScheduledTaskAction -Execute $powershellExe `
    -Argument "-NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand $encodedCommand" `
    -WorkingDirectory $fullInstallDir
$currentIdentity = [Security.Principal.WindowsIdentity]::GetCurrent().Name
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $currentIdentity
$principal = New-ScheduledTaskPrincipal -UserId $currentIdentity -LogonType Interactive -RunLevel Highest
$settings = New-ScheduledTaskSettingsSet -Hidden -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) `
    -ExecutionTimeLimit ([TimeSpan]::Zero) -DisallowStartIfOnBatteries:$false `
    -StopIfGoingOnBatteries:$false -MultipleInstances IgnoreNew
$task = New-ScheduledTask -Action $action -Trigger $trigger -Principal $principal -Settings $settings `
    -Description "Selkies DXGI Desktop Duplication capture in the interactive logon session."
Register-ScheduledTask -TaskName $TaskName -InputObject $task -Force | Out-Null

if (-not $SkipStart) {
    Start-ScheduledTask -TaskName $TaskName
    Start-Sleep -Seconds 2
}

$taskInfo = Get-ScheduledTaskInfo -TaskName $TaskName
$taskState = (Get-ScheduledTask -TaskName $TaskName).State
Write-Host "Scheduled task: $TaskName ($taskState)"
Write-Host "Mode: $Mode; output: $Output; fps: $Fps"
Write-Host "Log file: $fullLogFile (5 MiB x 2 backups)"
if (-not $SkipStart) {
    Write-Host "Last task result: $($taskInfo.LastTaskResult)"
} else {
    Write-Host "Start skipped by request."
}
