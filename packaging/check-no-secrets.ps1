<#
.SYNOPSIS
    Verify no private signing keys or secret files are tracked or staged in Git.
.DESCRIPTION
    Scans `git ls-files` and `git diff --cached --name-only` (with core.quotepath=false) for
    forbidden private key extensions/directories, and scans staged/tracked text blobs via
    `git grep` (fast single-process scan) for anchored PEM or PuTTY private key headers.
#>
$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Push-Location $repoRoot
try {
    Write-Host "[secret-check] Scanning tracked and staged paths/contents..."
    $forbiddenPattern = '(?i)(\.(key|priv|secret|pem|pfx|p12|p8|pkcs8|der|jks|keystore|age|gpg|asc|sk|ed25519|ed25519-key|ed25519-priv|slhdsa-key|slhdsa-priv)$|(^|[\\/])(id_ed25519|id_rsa)[^\\/]*$|(^|[\\/])(keys|secrets|\.secrets|signing-keys|\.notipop-signing)([\\/]|$)|(^|[\\/])\.env(\.|$))'

    $tracked = @(git -c core.quotepath=false ls-files)
    if ($LASTEXITCODE -ne 0) { throw "git ls-files failed" }
    $staged = @(git -c core.quotepath=false diff --cached --name-only)
    if ($LASTEXITCODE -ne 0) { throw "git diff --cached failed" }

    $hits = New-Object System.Collections.Generic.List[string]
    foreach ($p in ($tracked + $staged | Select-Object -Unique)) {
        if (-not $p) { continue }
        if ($p -match $forbiddenPattern) {
            $hits.Add("forbidden path: $p")
        }
    }

    # Fast single-process content scan using `git grep` (avoids spawning git per file on Windows).
    # Anchored to start-of-line so this script never matches its own pattern literal.
    $grepPattern = '^-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----|^PuTTY-User-Key-File-[0-9]+:'
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $stagedMatches = @(git -c core.quotepath=false grep -I -E -l --cached $grepPattern 2>$null)
        if ($LASTEXITCODE -eq 0) {
            foreach ($m in $stagedMatches) {
                if ($m) { $hits.Add("private key header in staged blob: $m") }
            }
        }
        $trackedMatches = @(git -c core.quotepath=false grep -I -E -l $grepPattern HEAD 2>$null)
        if ($LASTEXITCODE -eq 0) {
            foreach ($m in $trackedMatches) {
                if ($m) { $hits.Add("private key header in tracked file: $m") }
            }
        }
    }
    finally {
        $ErrorActionPreference = $prevEap
        $global:LASTEXITCODE = 0
    }

    if ($hits.Count -gt 0) {
        Write-Error ("Secret/private-key guard FAILED:`n  - " + ($hits -join "`n  - "))
        exit 1
    }
    Write-Host "[secret-check] OK (no private keys tracked or staged)."
    exit 0
}
finally {
    Pop-Location
}
