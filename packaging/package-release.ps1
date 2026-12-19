<#
.SYNOPSIS
    Build, verify, and package a portable Windows x64 release archive of vr-notifications.
.DESCRIPTION
    Compiles the release binary, runs clippy and unit/integration tests (unless -SkipTests is passed),
    generates a sample `vr-notifications.ron.example`, bundles documentation and required licenses
    (`LICENSE-MIT`, `LICENSE-APACHE`, and `OFL-NotoSansJP.txt` for the embedded font),
    creates `dist/vr-notifications-v<version>-win64.zip`, and writes LF-delimited `SHA256SUMS.txt`.
#>
param(
    [switch]$SkipTests
)

$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Push-Location $repoRoot
try {
    $cargoToml = Get-Content (Join-Path $repoRoot "Cargo.toml") -Raw
    if ($cargoToml -notmatch '(?ms)\[package\][^\[]*?^version\s*=\s*"([^"]+)"') {
        throw "Could not parse [package] version from Cargo.toml"
    }
    $version = $Matches[1]
    Write-Host "Packaging vr-notifications v$version (Windows x64)..."

    if (-not $SkipTests) {
        Write-Host "Running clippy and test suite..."
        cargo clippy --all-targets -- -D warnings
        if ($LASTEXITCODE -ne 0) { throw "cargo clippy failed" }
        cargo test --lib --test integration
        if ($LASTEXITCODE -ne 0) { throw "cargo test failed" }
    }

    Write-Host "Building release binary..."
    cargo build --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed" }

    $exePath = Join-Path $repoRoot "target\release\vr-notifications.exe"
    if (-not (Test-Path $exePath)) {
        throw "Missing release binary: $exePath"
    }

    $distRoot = Join-Path $repoRoot "dist"
    $bundleName = "vr-notifications-v$version-win64"
    $stageDir = Join-Path $distRoot $bundleName
    $zipPath = Join-Path $distRoot "$bundleName.zip"

    if (Test-Path $stageDir) { Remove-Item -Recurse -Force $stageDir }
    if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
    New-Item -ItemType Directory -Path (Join-Path $stageDir "docs") -Force | Out-Null

    Copy-Item $exePath -Destination (Join-Path $stageDir "vr-notifications.exe")
    Copy-Item (Join-Path $repoRoot "README.md") -Destination (Join-Path $stageDir "README.md")
    Copy-Item (Join-Path $repoRoot "docs\*.md") -Destination (Join-Path $stageDir "docs")
    Copy-Item (Join-Path $repoRoot "LICENSE-MIT") -Destination (Join-Path $stageDir "LICENSE-MIT")
    Copy-Item (Join-Path $repoRoot "LICENSE-APACHE") -Destination (Join-Path $stageDir "LICENSE-APACHE")
    Copy-Item (Join-Path $repoRoot "vendor\nexa-engine\assets\fonts\OFL-NotoSansJP.txt") `
        -Destination (Join-Path $stageDir "OFL-NotoSansJP.txt")

    $exampleConfig = Join-Path $stageDir "vr-notifications.ron.example"
    & $exePath --write-default-config $exampleConfig
    if ($LASTEXITCODE -ne 0) { throw "Failed to generate vr-notifications.ron.example" }

    Compress-Archive -Path "$stageDir\*" -DestinationPath $zipPath -CompressionLevel Optimal

    $stagedExe = Join-Path $stageDir "vr-notifications.exe"
    $exeHash = (Get-FileHash -Path $stagedExe -Algorithm SHA256).Hash.ToLowerInvariant()
    $zipHash = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $sumsPath = Join-Path $distRoot "SHA256SUMS.txt"
    $sumsBody = "$zipHash  $bundleName.zip`n$exeHash  $bundleName/vr-notifications.exe`n"
    [System.IO.File]::WriteAllText($sumsPath, $sumsBody, [System.Text.UTF8Encoding]::new($false))

    Write-Host ""
    Write-Host "Release archive created:"
    Write-Host "  $zipPath"
    Write-Host "  $sumsPath"
    Get-Content $sumsPath | ForEach-Object { Write-Host "  $_" }
}
finally {
    Pop-Location
}
