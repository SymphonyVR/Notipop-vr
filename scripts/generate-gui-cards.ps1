<#
.SYNOPSIS
    Generate every Notipop-VR GUI card PNG (notifications, SteamVR Dashboard tabs/states,
    and taskbar icon) for README.md and trailer production.

.PARAMETER OutDir
    Destination directory for generated PNGs (default: docs/assets/gui-cards).

.PARAMETER BuildProfile
    Cargo build profile: 'release' (default) or 'debug'.

.PARAMETER Only
    Optional substring filter to regenerate only matching card filenames.

.PARAMETER Upscale
    Optional Lanczos3 upscale factor (1..4, default 1). Use 2 for crisp 4K trailer overlays.

.PARAMETER HmdRes
    Simulated HMD-matched resolution (WxH) shown on the dashboard subtitle and HMD card.

.PARAMETER NoSheet
    Skip generating the combined gui-cards-sheet.png overview grid.

.PARAMETER Manifest
    Write cards.json metadata manifest alongside the generated PNGs.

.PARAMETER ReadmeSnippet
    Print ready-to-paste Markdown table/image snippets referencing OutDir.

.PARAMETER TrailerPack
    Also organize copies into <OutDir>/trailer/{notifications,dashboard,icons}/ for video editors.
#>
[CmdletBinding()]
param(
    [string]$OutDir = "docs/assets/gui-cards",
    [ValidateSet("release", "debug")]
    [string]$BuildProfile = "release",
    [string]$Only = "",
    [ValidateRange(1, 4)]
    [int]$Upscale = 1,
    [string]$HmdRes = "",
    [switch]$NoSheet,
    [switch]$Manifest,
    [switch]$ReadmeSnippet,
    [switch]$TrailerPack
)

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $RepoRoot
try {
    $ResolvedOut = if ([System.IO.Path]::IsPathRooted($OutDir)) {
        $OutDir
    } else {
        Join-Path $RepoRoot $OutDir
    }
    $OutRoot = [System.IO.Path]::GetPathRoot($ResolvedOut)
    if ($ResolvedOut -ne $OutRoot) {
        $ResolvedOut = $ResolvedOut.TrimEnd('\', '/')
    }

    $CargoArgs = @("run", "--example", "render_showcase")
    if ($BuildProfile -eq "release") {
        $CargoArgs += "--release"
    }
    $CargoArgs += "--"
    $CargoArgs += @("--out-dir", $ResolvedOut, "--upscale", "$Upscale")
    if ($Only) {
        $CargoArgs += @("--only", $Only)
    }
    if ($HmdRes) {
        $CargoArgs += @("--hmd-res", $HmdRes)
    }
    if ($NoSheet) {
        $CargoArgs += "--no-sheet"
    }
    if ($Manifest -or $TrailerPack) {
        $CargoArgs += "--write-manifest"
    }

    Write-Host "Running: cargo $($CargoArgs -join ' ')" -ForegroundColor Cyan
    & cargo @CargoArgs
    if ($LASTEXITCODE -ne 0) {
        throw "render_showcase failed with exit code $LASTEXITCODE"
    }

    if ($TrailerPack) {
        $ManifestPath = Join-Path $ResolvedOut "cards.json"
        $Entries = Get-Content -LiteralPath $ManifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
        $TrailerRoot = Join-Path $ResolvedOut "trailer"
        foreach ($Sub in @("notifications", "dashboard", "icons")) {
            New-Item -ItemType Directory -Force -Path (Join-Path $TrailerRoot $Sub) | Out-Null
        }
        foreach ($Entry in $Entries) {
            $SubDir = switch ($Entry.category) {
                "notification" { "notifications" }
                "dashboard"    { "dashboard" }
                default        { "icons" }
            }
            Copy-Item -Force `
                -LiteralPath (Join-Path $ResolvedOut $Entry.file) `
                -Destination (Join-Path (Join-Path $TrailerRoot $SubDir) $Entry.file)
        }
        Write-Host "Trailer pack staged at: $TrailerRoot" -ForegroundColor Green
    }

    if ($ReadmeSnippet) {
        $RelPrefix = ($OutDir -replace '\\', '/').TrimEnd('/')
        Write-Host ""
        Write-Host "=== README.md Snippet ===" -ForegroundColor Yellow
        Write-Output @"
## UI Showcase

![Notipop-VR GUI Cards Overview]($RelPrefix/gui-cards-sheet.png)

### Notification Cards

| Card | Preview |
| --- | --- |
| Discord Notification | ![Discord Notification]($RelPrefix/notification-discord.png) |
| Full-Bleed Rounded Icon | ![Full-Bleed Rounded Icon]($RelPrefix/notification-fullbleed-icon.png) |
| Circular Avatar Crop | ![Circular Avatar Crop]($RelPrefix/notification-circle-avatar.png) |
| Steam Invite Card | ![Steam Invite Card]($RelPrefix/notification-steam.png) |
| Monogram Fallback | ![Monogram Fallback]($RelPrefix/notification-monogram-fallback.png) |
| Multilingual CJK | ![Multilingual CJK]($RelPrefix/notification-multilingual.png) |
| Privacy (Hide Body) | ![Privacy Hide Body]($RelPrefix/notification-privacy-body.png) |
| Privacy (Hide All) | ![Privacy Hide All]($RelPrefix/notification-privacy-all.png) |
| Dashboard Preview Card | ![Dashboard Preview Card]($RelPrefix/notification-preview.png) |
| HMD-Matched PPD Card | ![HMD-Matched PPD Card]($RelPrefix/notification-discord-hmd-matched.png) |

### SteamVR Dashboard Settings

| Placement & Size | Appearance & Behavior |
| --- | --- |
| ![Placement Saved]($RelPrefix/dashboard-placement-saved.png) | ![Appearance WinRT]($RelPrefix/dashboard-appearance-winrt.png) |
| ![Placement Unapplied]($RelPrefix/dashboard-placement-unapplied.png) | ![Appearance WpnDB Fallback]($RelPrefix/dashboard-appearance-wpndb-fallback.png) |
| ![Placement Applied]($RelPrefix/dashboard-placement-applied-unsaved.png) | ![Appearance Custom Toggles]($RelPrefix/dashboard-appearance-toggles.png) |

| Animation (Default) | Animation (Playing Preview) |
| --- | --- |
| ![Animation Default]($RelPrefix/dashboard-animation-default.png) | ![Animation Preview Playing]($RelPrefix/dashboard-animation-preview-playing.png) |

![Save Failed Banner]($RelPrefix/dashboard-status-save-failed.png)

### SteamVR Taskbar Icon

![SteamVR Taskbar Icon]($RelPrefix/steamvr-taskbar-icon.png)
"@
    }
} finally {
    Pop-Location
}
