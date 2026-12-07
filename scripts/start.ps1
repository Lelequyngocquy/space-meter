# Local debug launcher for SpaceMeter (gitignored under /scripts/).
# Builds debug binaries, starts SpaceMeter service (console Admin by default, or LocalSystem SCM with -AsService),
# waits until Named Pipe `\\.\pipe\SpaceMeterService` is ready, then launches Tray + UI in the current user session.
# Usage:
#   .\scripts\start.ps1                # Debug build + start Service (Admin console) + Tray + UI
#   .\scripts\start.ps1 -AsService     # Register & start LocalSystem Windows Service (SpaceMeterService) + Tray + UI
#   .\scripts\start.ps1 -NoBuild       # Skip cargo build and relaunch existing debug binaries
#   .\scripts\start.ps1 -Release       # Build & launch target\release instead of target\debug
#   .\scripts\start.ps1 -ServiceOnly   # Start only the background service
#   .\scripts\start.ps1 -NoTray        # Start Service + UI without Tray
#   .\scripts\start.ps1 -NoUi          # Start Service + Tray without opening UI window

param(
    [switch]$Release,
    [switch]$AsService,
    [switch]$NoBuild,
    [switch]$NoTray,
    [switch]$NoUi,
    [switch]$ServiceOnly,
    [switch]$StartScmElevatedOnly,
    [string]$ServiceExeOverride = ""
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
$StopScript = Join-Path $PSScriptRoot "stop.ps1"
$ProfileDir = if ($Release) { "release" } else { "debug" }
$BinDir = Join-Path $RepoRoot "target\$ProfileDir"

function Test-IsAdmin {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($id)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Test-PipeReady {
    try {
        return ([System.IO.Directory]::GetFiles('\\.\pipe\') -contains '\\.\pipe\SpaceMeterService')
    } catch {
        return $false
    }
}

function Start-WindowsSystemService {
    param([string]$ExePath)
    $existing = Get-Service -Name "SpaceMeterService" -ErrorAction SilentlyContinue
    if ($null -ne $existing) {
        if ($existing.Status -ne "Stopped") {
            & sc.exe stop SpaceMeterService | Out-Null
            Start-Sleep -Milliseconds 600
        }
        & sc.exe config SpaceMeterService binPath= "`"$ExePath`" --service" | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "sc.exe config SpaceMeterService failed" }
    } else {
        & $ExePath install
        if ($LASTEXITCODE -ne 0) { throw "spacemeter-service.exe install failed" }
    }
    & sc.exe start SpaceMeterService | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "sc.exe start SpaceMeterService failed" }
}

if ($StartScmElevatedOnly) {
    Start-WindowsSystemService -ExePath $ServiceExeOverride
    exit 0
}

Push-Location $RepoRoot
try {
    & $StopScript -Quiet
    if ($LASTEXITCODE -ne 0) { throw "Failed to stop existing SpaceMeter processes" }

    if (-not $NoBuild) {
        Write-Host "==> Building SpaceMeter ($ProfileDir)..." -ForegroundColor Cyan
        if ($Release) {
            cargo build --release --workspace
        } else {
            cargo build --workspace
        }
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    }

    $ServiceExe = Join-Path $BinDir "spacemeter-service.exe"
    $TrayExe = Join-Path $BinDir "spacemeter-tray.exe"
    $UiExe = Join-Path $BinDir "spacemeter-ui.exe"
    $RequiredBins = @($ServiceExe)
    if (-not $ServiceOnly -and -not $NoTray) { $RequiredBins += $TrayExe }
    if (-not $ServiceOnly -and -not $NoUi) { $RequiredBins += $UiExe }
    foreach ($exe in $RequiredBins) {
        if (-not (Test-Path $exe)) {
            throw "Binary not found: $exe (run without -NoBuild first)"
        }
    }

    if ($AsService) {
        if (Test-IsAdmin) {
            Write-Host "==> Starting LocalSystem Windows Service (SpaceMeterService -> $ProfileDir)..." -ForegroundColor Cyan
            Start-WindowsSystemService -ExePath $ServiceExe
        } else {
            Write-Host "==> Requesting Administrator permission (UAC) to start SpaceMeterService..." -ForegroundColor Yellow
            $argList = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "`"$PSCommandPath`"", "-StartScmElevatedOnly", "-ServiceExeOverride", "`"$ServiceExe`"")
            Start-Process -FilePath "powershell.exe" -ArgumentList $argList -Verb RunAs -Wait -WindowStyle Hidden
        }
    } else {
        if (Test-IsAdmin) {
            Write-Host "==> Starting spacemeter-service (run-console, Admin)..." -ForegroundColor Cyan
            Start-Process -FilePath $ServiceExe -ArgumentList "run-console" -WorkingDirectory $RepoRoot -WindowStyle Minimized | Out-Null
        } else {
            Write-Host "==> Requesting Administrator permission (UAC) for spacemeter-service..." -ForegroundColor Yellow
            try {
                Start-Process -FilePath $ServiceExe -ArgumentList "run-console" -WorkingDirectory $RepoRoot -Verb RunAs -WindowStyle Minimized | Out-Null
            } catch {
                throw "UAC cancelled or failed to launch spacemeter-service: $_"
            }
        }
    }

    Write-Host "==> Waiting for SpaceMeterService Named Pipe (DB open / recovery)..." -ForegroundColor Cyan
    $deadline = (Get-Date).AddSeconds(45)
    $pipeReady = $false
    while ((Get-Date) -lt $deadline) {
        if (Test-PipeReady) {
            $pipeReady = $true
            break
        }
        $svcAlive = @(Get-Process -Name "spacemeter-service" -ErrorAction SilentlyContinue)
        if ($svcAlive.Count -eq 0 -and -not $AsService) {
            throw "spacemeter-service.exe exited before opening Named Pipe."
        }
        Start-Sleep -Milliseconds 200
    }
    if (-not $pipeReady) {
        Write-Warning "Named Pipe '\\.\pipe\SpaceMeterService' did not appear within 45s; UI will retry automatically every 2s."
    }

    if (-not $ServiceOnly -and -not $NoTray) {
        Write-Host "==> Starting spacemeter-tray ($ProfileDir)..." -ForegroundColor Cyan
        Start-Process -FilePath $TrayExe -WorkingDirectory $RepoRoot -WindowStyle Hidden | Out-Null
    }

    if (-not $ServiceOnly -and -not $NoUi) {
        Write-Host "==> Starting spacemeter-ui ($ProfileDir)..." -ForegroundColor Cyan
        Start-Process -FilePath $UiExe -WorkingDirectory $RepoRoot | Out-Null
    }

    Write-Host "==> SpaceMeter ($ProfileDir) started. Run '.\scripts\stop.ps1' to stop all components." -ForegroundColor Green
}
finally {
    Pop-Location
}
exit 0
