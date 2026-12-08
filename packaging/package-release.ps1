param(
    [string]$Version = "0.1.2",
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

    $DistDir = Join-Path $RepoRoot "target\dist"
    if (Test-Path $DistDir) { Remove-Item $DistDir -Recurse -Force }
    New-Item -ItemType Directory -Path $DistDir -Force | Out-Null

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
    $IsccPath = $null
    $IsccCmd = Get-Command "ISCC.exe" -ErrorAction SilentlyContinue
    if ($null -ne $IsccCmd) {
        $IsccPath = $IsccCmd.Source
    } elseif (Test-Path "C:\Program Files (x86)\Inno Setup 6\ISCC.exe") {
        $IsccPath = "C:\Program Files (x86)\Inno Setup 6\ISCC.exe"
    }
    if ($null -ne $IsccPath) {
        Write-Host "==> Building Inno Setup installer v$Version..." -ForegroundColor Cyan
        & $IsccPath "/DMyAppVersion=$Version" "packaging\inno\spacemeter.iss"
        if ($LASTEXITCODE -ne 0) { throw "Inno Setup ISCC failed" }
        $SetupExe = Join-Path $DistDir "SpaceMeter-Setup-v$Version-x64.exe"
        if (Test-Path $SetupExe) { $PrimaryAsset = $SetupExe }
    }

    $Wix = Get-Command "wix.exe" -ErrorAction SilentlyContinue
    if ($null -ne $Wix) {
        Write-Host "==> Building WiX MSI installer v$Version..." -ForegroundColor Cyan
        $ReleaseDir = Join-Path $RepoRoot "target\release"
        & $Wix.Source build -arch x64 -d "ProductVersion=$Version" -d "ReleaseDir=$ReleaseDir" "packaging\wix\spacemeter.wxs" -o (Join-Path $DistDir "SpaceMeter-v$Version-x64.msi")
        if ($LASTEXITCODE -ne 0) { throw "WiX MSI build failed" }
    }

    $PrimaryName = Split-Path -Leaf $PrimaryAsset
    $PrimarySha = (Get-FileHash -Algorithm SHA256 -LiteralPath $PrimaryAsset).Hash.ToLowerInvariant()
    $CommitSha = if ($env:GITHUB_SHA) { $env:GITHUB_SHA } else { "" }
    $RunId = if ($env:GITHUB_RUN_ID) { $env:GITHUB_RUN_ID } else { "" }
    $Manifest = [ordered]@{
        version              = $Version
        download_url         = "$RepoUrl/releases/download/v$Version/$PrimaryName"
        sha256               = $PrimarySha
        file_name            = $PrimaryName
        require_authenticode = $false
        commit_sha           = $CommitSha
        workflow_run_id      = $RunId
        release_notes_en     = "SpaceMeter v$Version automated GitHub Actions release"
        release_notes_vi     = "Bản phát hành tự động SpaceMeter v$Version từ GitHub Actions"
    }
    $Utf8NoBom = [System.Text.UTF8Encoding]::new($false)
    $ManifestJson = $Manifest | ConvertTo-Json -Depth 4
    [System.IO.File]::WriteAllText((Join-Path $DistDir "release-manifest.json"), $ManifestJson, $Utf8NoBom)

    $WingetTemplate = Get-Content "packaging\winget\SpaceMeter.SpaceMeter.installer.yaml" -Raw
    $WingetOut = $WingetTemplate -replace 'PackageVersion:\s*[^\r\n]+', "PackageVersion: $Version"
    $WingetOut = $WingetOut -replace 'v[0-9]+\.[0-9]+\.[0-9]+', "v$Version"
    $WingetOut = $WingetOut -replace 'InstallerSha256:\s*[0-9a-fA-F]+', "InstallerSha256: $($PrimarySha.ToUpperInvariant())"
    [System.IO.File]::WriteAllText((Join-Path $DistDir "SpaceMeter.SpaceMeter.installer.yaml"), $WingetOut, $Utf8NoBom)

    $Sums = Get-ChildItem $DistDir -File | ForEach-Object {
        $h = (Get-FileHash -Algorithm SHA256 -LiteralPath $_.FullName).Hash.ToLowerInvariant()
        "$h  $($_.Name)"
    }
    [System.IO.File]::WriteAllText((Join-Path $DistDir "SHA256SUMS"), ($Sums -join "`n"), $Utf8NoBom)
    Write-Host "==> Release artifacts packaged in $DistDir (primary: $PrimaryName)" -ForegroundColor Green
}
finally {
    Pop-Location
}
