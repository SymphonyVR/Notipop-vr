<#
.SYNOPSIS
    Verify no private signing keys or secret files are tracked or staged in Git.
.DESCRIPTION
    Scans `git ls-files` and `git diff --cached --name-only` (with core.quotepath=false) for
    forbidden private key extensions/directories and scans blob contents directly from the Git
    index/tree for PEM or PuTTY private key headers.
#>
$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Push-Location $repoRoot
try {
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

    $maxScanBytes = 2 * 1024 * 1024
    # Anchor PuTTY header to start-of-line so this script never matches its own pattern literal.
    $contentSecretPattern = '(?m)^-{5}BEGIN [A-Z0-9 ]*PRIVATE KEY-{5}|^PuTTY-User-Key-File-\d+:'
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        foreach ($p in ($staged | Select-Object -Unique)) {
            if (-not $p) { continue }
            $sizeText = git -c core.quotepath=false cat-file -s ":$p" 2>$null
            if ($LASTEXITCODE -ne 0 -or -not ($sizeText -match '^\d+$')) { continue }
            if ([int64]$sizeText -gt $maxScanBytes) { continue }
            $blob = git -c core.quotepath=false show ":$p" 2>$null
            if ($LASTEXITCODE -ne 0) { continue }
            $joined = $blob -join "`n"
            if ($joined -match $contentSecretPattern) {
                $hits.Add("private key header in staged blob: $p")
            }
        }
        foreach ($p in ($tracked | Select-Object -Unique)) {
            if (-not $p) { continue }
            if ($p -match '\.(png|jpg|jpeg|bmp|ico|zip|mp4|wav|ttf|otf|exe|dll|lib|pdb|bin)$') { continue }
            $sizeText = git -c core.quotepath=false cat-file -s "HEAD:$p" 2>$null
            if ($LASTEXITCODE -ne 0 -or -not ($sizeText -match '^\d+$')) { continue }
            if ([int64]$sizeText -gt $maxScanBytes) { continue }
            $blob = git -c core.quotepath=false show "HEAD:$p" 2>$null
            if ($LASTEXITCODE -ne 0) { continue }
            $joined = $blob -join "`n"
            if ($joined -match $contentSecretPattern) {
                $hits.Add("private key header in tracked file: $p")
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
    Write-Host "Secret/private-key guard passed (no private keys tracked or staged)."
    exit 0
}
finally {
    Pop-Location
}
