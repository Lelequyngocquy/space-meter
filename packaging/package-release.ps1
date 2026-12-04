param(
    [string]$Version = "0.1.0",
    [string]$RepoUrl = "https://github.com/Lelequyngocquy/space-meter",
    [switch]$SkipCargoBuild
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $RepoRoot
try {
    if (-not $SkipCargoBuild) {
        Write-Host "==> Building release workspace binaries..." -ForegroundColor Cyan
        cargo build --release --workspace
        if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed" }
    }

    $DistDir = Join-Path $RepoRoot "dist"
    if (Test-Path $DistDir) { Remove-Item $DistDir -Recurse -Force }
    New-Item -ItemType Directory -Path $DistDir | Out-Null

    $CliStaging = Join-Path $DistDir "portable-cli"
    New-Item -ItemType Directory -Path $CliStaging | Out-Null
    Copy-Item "target\release\spacemeter-cli.exe" $CliStaging
    Copy-Item "README.md" $CliStaging
    Copy-Item "LICENSE" $CliStaging
    $CliZip = Join-Path $DistDir "SpaceMeter-Portable-CLI-v$Version-x64.zip"
    Compress-Archive -Path "$CliStaging\*" -DestinationPath $CliZip -Force
    Remove-Item $CliStaging -Recurse -Force

    $SuiteStaging = Join-Path $DistDir "suite"
    New-Item -ItemType Directory -Path $SuiteStaging | Out-Null
    foreach ($bin in @("spacemeter-service.exe", "spacemeter-tray.exe", "spacemeter-ui.exe", "spacemeter-cli.exe")) {
        Copy-Item (Join-Path "target\release" $bin) $SuiteStaging
    }
    Copy-Item "README.md" $SuiteStaging
    Copy-Item "LICENSE" $SuiteStaging
    $SuiteZip = Join-Path $DistDir "SpaceMeter-Suite-v$Version-x64.zip"
    Compress-Archive -Path "$SuiteStaging\*" -DestinationPath $SuiteZip -Force
    Remove-Item $SuiteStaging -Recurse -Force

    $PrimaryAsset = $SuiteZip
    $Iscc = Get-Command "ISCC.exe" -ErrorAction SilentlyContinue
    if ($null -ne $Iscc) {
        Write-Host "==> Building Inno Setup installer..." -ForegroundColor Cyan
        & $Iscc.Source "packaging\inno\spacemeter.iss"
        if ($LASTEXITCODE -eq 0) {
            $SetupExe = Join-Path $DistDir "SpaceMeter-Setup-v$Version-x64.exe"
            if (Test-Path $SetupExe) { $PrimaryAsset = $SetupExe }
        }
    }

    $Wix = Get-Command "wix.exe" -ErrorAction SilentlyContinue
    if ($null -ne $Wix) {
        Write-Host "==> Building WiX MSI installer..." -ForegroundColor Cyan
        & $Wix.Source build "packaging\wix\spacemeter.wxs" -o (Join-Path $DistDir "SpaceMeter-v$Version-x64.msi")
    }

    $PrimaryName = Split-Path -Leaf $PrimaryAsset
    $PrimarySha = (Get-FileHash -Algorithm SHA256 -LiteralPath $PrimaryAsset).Hash.ToLowerInvariant()
    $Manifest = [ordered]@{
        version              = $Version
        download_url         = "$RepoUrl/releases/download/v$Version/$PrimaryName"
        sha256               = $PrimarySha
        file_name            = $PrimaryName
        require_authenticode = $false
        release_notes_en     = "SpaceMeter v$Version release"
        release_notes_vi     = "Bản phát hành SpaceMeter v$Version"
    }
    $ManifestJson = $Manifest | ConvertTo-Json -Depth 4
    Set-Content -Path (Join-Path $DistDir "release-manifest.json") -Value $ManifestJson -Encoding UTF8

    $Sums = Get-ChildItem $DistDir -File | ForEach-Object {
        $h = (Get-FileHash -Algorithm SHA256 -LiteralPath $_.FullName).Hash.ToLowerInvariant()
        "$h  $($_.Name)"
    }
    Set-Content -Path (Join-Path $DistDir "SHA256SUMS") -Value ($Sums -join "`n") -Encoding UTF8
    Write-Host "==> Release artifacts packaged in $DistDir" -ForegroundColor Green
}
finally {
    Pop-Location
}
