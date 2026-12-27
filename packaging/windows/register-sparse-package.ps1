<#
.SYNOPSIS
    Builds and registers a signed sparse MSIX package for notipop-vr.exe
    so Windows grants Package Identity and UserNotificationListener capability.

.EXAMPLE
    .\packaging\windows\register-sparse-package.ps1 -Profile release
#>
param(
    [ValidateSet("debug", "release")]
    [string]$Profile = "release",
    [switch]$Unregister
)

$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$ExternalDir = Join-Path $RepoRoot "target\$Profile"
$ExePath = Join-Path $ExternalDir "notipop-vr.exe"
$StageDir = Join-Path $RepoRoot "target\msix-stage"
$MsixPath = Join-Path $RepoRoot "target\NexaVR.Notifications.msix"

if ($Unregister) {
    Get-AppxPackage -Name "NexaVR.Notifications" -Publisher "CN=NexaVRDev" | Remove-AppxPackage
    Write-Host "Unregistered NexaVR.Notifications sparse package."
    exit 0
}

if (-not (Test-Path $ExePath)) {
    throw "Executable not found at $ExePath. Run 'cargo build --$Profile' first."
}

# Locate Windows SDK tools (makeappx.exe and signtool.exe).
$SdkBinRoot = "C:\Program Files (x86)\Windows Kits\10\bin"
$SdkDir = Get-ChildItem $SdkBinRoot -Directory |
    Where-Object { ($_.Name -as [version]) -ne $null -and (Test-Path (Join-Path $_.FullName "x64\makeappx.exe")) } |
    Sort-Object { [version]$_.Name } -Descending |
    Select-Object -First 1

if (-not $SdkDir) {
    throw "Windows 10/11 SDK tools (makeappx.exe, signtool.exe) not found under $SdkBinRoot."
}
$MakeAppx = Join-Path $SdkDir.FullName "x64\makeappx.exe"
$SignTool = Join-Path $SdkDir.FullName "x64\signtool.exe"

# Stage manifest and minimal valid PNG icons.
if (Test-Path $StageDir) { Remove-Item $StageDir -Recurse -Force }
New-Item -ItemType Directory -Path (Join-Path $StageDir "Assets") -Force | Out-Null
Copy-Item (Join-Path $PSScriptRoot "AppxManifest.xml") (Join-Path $StageDir "AppxManifest.xml")

# Generate minimal valid placeholder PNGs using .NET System.Drawing if not already present.
Add-Type -AssemblyName System.Drawing
function New-PlaceholderPng([string]$OutPath, [int]$Size) {
    $bmp = New-Object System.Drawing.Bitmap($Size, $Size)
    $gfx = [System.Drawing.Graphics]::FromImage($bmp)
    $gfx.Clear([System.Drawing.Color]::FromArgb(255, 24, 34, 52))
    $pen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(255, 96, 165, 250), 2)
    $gfx.DrawRectangle($pen, 2, 2, $Size - 5, $Size - 5)
    $bmp.Save($OutPath, [System.Drawing.Imaging.ImageFormat]::Png)
    $pen.Dispose(); $gfx.Dispose(); $bmp.Dispose()
}

New-PlaceholderPng (Join-Path $StageDir "Assets\StoreLogo.png") 50
New-PlaceholderPng (Join-Path $StageDir "Assets\Square44x44Logo.png") 44
New-PlaceholderPng (Join-Path $StageDir "Assets\Square150x150Logo.png") 150

if (Test-Path $MsixPath) { Remove-Item $MsixPath -Force }
& $MakeAppx pack /d $StageDir /p $MsixPath
if ($LASTEXITCODE -ne 0) { throw "makeappx pack failed with exit code $LASTEXITCODE" }

# Create or reuse local development code-signing certificate matching CN=NexaVRDev.
$Cert = Get-ChildItem Cert:\CurrentUser\My |
    Where-Object {
        $_.Subject -eq "CN=NexaVRDev" -and
        $_.HasPrivateKey -and
        $_.NotAfter -gt (Get-Date) -and
        ($_.EnhancedKeyUsageList | Where-Object { $_.ObjectId -eq "1.3.6.1.5.5.7.3.3" })
    } |
    Select-Object -First 1

if (-not $Cert) {
    Write-Host "Creating local self-signed development certificate (CN=NexaVRDev)..."
    $Cert = New-SelfSignedCertificate `
        -Type Custom `
        -Subject "CN=NexaVRDev" `
        -KeyUsage DigitalSignature `
        -FriendlyName "NexaVR Local Development Signing" `
        -CertStoreLocation "Cert:\CurrentUser\My" `
        -TextExtension @("2.5.29.37={text}1.3.6.1.5.5.7.3.3", "2.5.29.19={text}")
}

& $SignTool sign /fd SHA256 /sha1 $Cert.Thumbprint $MsixPath
if ($LASTEXITCODE -ne 0) { throw "signtool sign failed with exit code $LASTEXITCODE" }

Write-Host ""
Write-Host "Sparse package built and signed at: $MsixPath"
Write-Host "Note: For local development only, enable Windows Developer Mode."
Write-Host "Do NOT trust self-signed CN=NexaVRDev certificates in LocalMachine\TrustedPeople."
Write-Host ""

Add-AppxPackage -Path $MsixPath -ExternalLocation $ExternalDir
Write-Host "Registered NexaVR.Notifications with external location: $ExternalDir"
