# Local debug stop helper for SpaceMeter (gitignored under /scripts/).
# Stops UI, Tray, debug console service, and SCM SpaceMeterService (elevates via UAC only if needed).
# Usage:
#   .\scripts\stop.ps1
#   .\scripts\stop.ps1 -Quiet

param(
    [switch]$Quiet,
    [switch]$ElevatedOnly
)

$ErrorActionPreference = "Stop"

function Test-IsAdmin {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($id)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Stop-TargetProcesses {
    param([string[]]$Names)
    foreach ($name in $Names) {
        $procs = Get-Process -Name $name -ErrorAction SilentlyContinue
        foreach ($p in $procs) {
            try {
                Stop-Process -Id $p.Id -Force -ErrorAction Stop
            } catch {
                # Elevated processes are handled in the admin step below.
            }
        }
    }
}

function Stop-ElevatedTargets {
    $svc = Get-Service -Name "SpaceMeterService" -ErrorAction SilentlyContinue
    if ($null -ne $svc -and $svc.Status -ne "Stopped") {
        & sc.exe stop SpaceMeterService | Out-Null
        $deadline = (Get-Date).AddSeconds(5)
        while ((Get-Date) -lt $deadline) {
            $svc.Refresh()
            if ($svc.Status -eq "Stopped") { break }
            Start-Sleep -Milliseconds 150
        }
    }
    Stop-TargetProcesses -Names @("spacemeter-service", "spacemeter-tray", "spacemeter-ui")
}

if ($ElevatedOnly) {
    Stop-ElevatedTargets
    exit 0
}

Stop-TargetProcesses -Names @("spacemeter-ui", "spacemeter-tray", "spacemeter-service")

$svcRunning = $false
$svc = Get-Service -Name "SpaceMeterService" -ErrorAction SilentlyContinue
if ($null -ne $svc -and $svc.Status -ne "Stopped") {
    $svcRunning = $true
}
$remaining = @(Get-Process -Name "spacemeter-service", "spacemeter-tray", "spacemeter-ui" -ErrorAction SilentlyContinue)

if ($svcRunning -or $remaining.Count -gt 0) {
    if (Test-IsAdmin) {
        Stop-ElevatedTargets
    } else {
        if (-not $Quiet) {
            Write-Host "==> Requesting Administrator permission (UAC) to stop elevated SpaceMeter service..." -ForegroundColor Yellow
        }
        $argList = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "`"$PSCommandPath`"", "-ElevatedOnly")
        try {
            Start-Process -FilePath "powershell.exe" -ArgumentList $argList -Verb RunAs -Wait -WindowStyle Hidden
        } catch {
            Write-Error "Cancelled or failed to stop elevated SpaceMeter service: $_"
            exit 1
        }
    }
}

$waitDeadline = (Get-Date).AddSeconds(3)
while ((Get-Date) -lt $waitDeadline) {
    $alive = @(Get-Process -Name "spacemeter-service", "spacemeter-tray", "spacemeter-ui" -ErrorAction SilentlyContinue)
    if ($alive.Count -eq 0) { break }
    Start-Sleep -Milliseconds 100
}

if (-not $Quiet) {
    $stillAlive = @(Get-Process -Name "spacemeter-service", "spacemeter-tray", "spacemeter-ui" -ErrorAction SilentlyContinue)
    if ($stillAlive.Count -eq 0) {
        Write-Host "==> SpaceMeter stopped cleanly." -ForegroundColor Green
    } else {
        Write-Warning "Some SpaceMeter processes are still running: $(($stillAlive | Select-Object -ExpandProperty Name) -join ', ')"
    }
}
exit 0
