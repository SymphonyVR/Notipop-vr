<#
.SYNOPSIS
    Build, verify, and package a portable Windows x64 release archive of Notipop-VR.
.DESCRIPTION
    Runs the private-key/secret guard, compiles the release binary (`notipop-vr.exe`),
    runs scoped clippy (`--no-deps`) and unit/integration/FIPS-205-KAT tests (unless -SkipTests
    is passed), generates a sample `notipop-vr.ron.example`, bundles documentation and required
    licenses (`LICENSE-MIT`, `LICENSE-APACHE`, and `OFL-NotoSansJP.txt`), creates
    `dist/notipop-vr-v<version>-win64.zip`, writes LF-delimited `SHA256SUMS.txt`, and verifies
    the archive passes Notipop-VR's zip_guard safety checks.

    Pass `-Sign` to additionally generate `SHA256SUMS.txt.sig` and `SHA256SUMS.txt.slhdsa`
    using offline keys stored strictly OUTSIDE this repository via `packaging/sign-release.ps1`.
#>
param(
    [switch]$SkipTests,
    [switch]$Sign,
    [string]$Ed25519KeyPath,
    [string]$SlhDsaKeyPath
)

$ErrorActionPreference = "Stop"

if (-not $Sign -and ($Ed25519KeyPath -or $SlhDsaKeyPath)) {
    throw "Key path arguments (-Ed25519KeyPath / -SlhDsaKeyPath) require -Sign."
}

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Push-Location $repoRoot
try {
    $global:LASTEXITCODE = 0
    & (Join-Path $PSScriptRoot "check-no-secrets.ps1")
    if ($LASTEXITCODE -ne 0) { throw "Secret/private-key guard failed" }

    $cargoToml = Get-Content (Join-Path $repoRoot "Cargo.toml") -Raw
    if ($cargoToml -notmatch '(?ms)\[package\][^\[]*?^version\s*=\s*"([^"]+)"') {
        throw "Could not parse [package] version from Cargo.toml"
    }
    $version = $Matches[1]
    Write-Host "Packaging Notipop-VR v$version (Windows x64)..."

    if (-not $SkipTests) {
        Write-Host "Running scoped clippy and test suite..."
        cargo clippy -p vr-notifications -p github-auto-updater --no-deps --all-targets -- -D warnings
        if ($LASTEXITCODE -ne 0) { throw "cargo clippy failed" }
        cargo test -p github-auto-updater --lib --test fips205_kat
        if ($LASTEXITCODE -ne 0) { throw "github-auto-updater tests failed" }
        cargo test -p vr-notifications --lib --test integration
        if ($LASTEXITCODE -ne 0) { throw "vr-notifications tests failed" }
    }

    Write-Host "Building release binary..."
    cargo build --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed" }

    $exePath = Join-Path $repoRoot "target\release\notipop-vr.exe"
    if (-not (Test-Path $exePath)) {
        throw "Missing release binary: $exePath"
    }

    $distRoot = Join-Path $repoRoot "dist"
    $bundleName = "notipop-vr-v$version-win64"
    $stageDir = Join-Path $distRoot $bundleName
    $zipPath = Join-Path $distRoot "$bundleName.zip"
    $sumsPath = Join-Path $distRoot "SHA256SUMS.txt"

    if (Test-Path $stageDir) { Remove-Item -Recurse -Force $stageDir }
    if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
    if (Test-Path "$sumsPath.sig") { Remove-Item -Force "$sumsPath.sig" }
    if (Test-Path "$sumsPath.slhdsa") { Remove-Item -Force "$sumsPath.slhdsa" }
    New-Item -ItemType Directory -Path (Join-Path $stageDir "docs") -Force | Out-Null

    Copy-Item $exePath -Destination (Join-Path $stageDir "notipop-vr.exe")
    Copy-Item (Join-Path $repoRoot "README.md") -Destination (Join-Path $stageDir "README.md")
    Copy-Item (Join-Path $repoRoot "docs\*.md") -Destination (Join-Path $stageDir "docs")
    Copy-Item (Join-Path $repoRoot "LICENSE-MIT") -Destination (Join-Path $stageDir "LICENSE-MIT")
    Copy-Item (Join-Path $repoRoot "LICENSE-APACHE") -Destination (Join-Path $stageDir "LICENSE-APACHE")
    Copy-Item (Join-Path $repoRoot "vendor\nexa-engine\assets\fonts\OFL-NotoSansJP.txt") `
        -Destination (Join-Path $stageDir "OFL-NotoSansJP.txt")

    $exampleConfig = Join-Path $stageDir "notipop-vr.ron.example"
    & $exePath --write-default-config $exampleConfig
    if ($LASTEXITCODE -ne 0) { throw "Failed to generate notipop-vr.ron.example" }

    # Pack under a single root wrapper directory so `SHA256SUMS.txt` entry `<bundle>/notipop-vr.exe`
    # matches the extracted layout checked by `github_auto_updater`.
    Compress-Archive -Path $stageDir -DestinationPath $zipPath -CompressionLevel Optimal

    $stagedExe = Join-Path $stageDir "notipop-vr.exe"
    $exeHash = (Get-FileHash -Path $stagedExe -Algorithm SHA256).Hash.ToLowerInvariant()
    $zipHash = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $sumsBody = "$zipHash  $bundleName.zip`n$exeHash  $bundleName/notipop-vr.exe`n"
    [System.IO.File]::WriteAllText($sumsPath, $sumsBody, [System.Text.UTF8Encoding]::new($false))

    # Sanity-check the archive entry layout matches `zip_guard` expectations.
    try {
        $env:NOTIPOP_VERIFY_ZIP_PATH = $zipPath
        cargo test -p github-auto-updater --test zip_compat -- --nocapture
        $zipTestRc = $LASTEXITCODE
    }
    finally {
        Remove-Item Env:\NOTIPOP_VERIFY_ZIP_PATH -ErrorAction SilentlyContinue
    }
    if ($zipTestRc -ne 0) { throw "zip_guard validation FAILED on $zipPath" }

    if ($Sign) {
        $global:LASTEXITCODE = 0
        $signParams = @{ SumsPath = $sumsPath }
        if ($Ed25519KeyPath) { $signParams.Ed25519KeyPath = $Ed25519KeyPath }
        if ($SlhDsaKeyPath) { $signParams.SlhDsaKeyPath = $SlhDsaKeyPath }
        & (Join-Path $PSScriptRoot "sign-release.ps1") @signParams
        if ($LASTEXITCODE -ne 0) { throw "sign-release.ps1 failed" }
    } else {
        Write-Warning "Archive is UNSIGNED (no -Sign flag). Auto-updater will refuse unsigned releases."
    }

    Write-Host ""
    Write-Host "Release archive created:"
    Write-Host "  $zipPath"
    Write-Host "  $sumsPath"
    Get-Content $sumsPath | ForEach-Object { Write-Host "  $_" }
}
finally {
    Pop-Location
}
