<#
.SYNOPSIS
    Sign `dist/SHA256SUMS.txt` offline with hybrid Ed25519 + FIPS 205 SLH-DSA-SHA2-128s keys.
.DESCRIPTION
    Enforces that private signing keys NEVER live inside the git repository working tree
    (canonicalized via Win32 GetFinalPathNameByHandleW to block 8.3 short names, `\\?\`,
    UNC loopback, `subst` drives, and junctions/symlinks).
    Produces:
      - `<SumsPath>.sig`    (raw 64-byte or 128-hex RFC 8032 Ed25519 detached signature)
      - `<SumsPath>.slhdsa` (raw 7856-byte FIPS 205 SLH-DSA-SHA2-128s pure detached signature)

    Pass offline signer executables/commands via `-Ed25519SignCmd` and `-SlhDsaSignCmd`
    (or env vars `NOTIPOP_ED25519_SIGN_CMD` / `NOTIPOP_SLHDSA_SIGN_CMD`).
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$SumsPath,

    [string]$Ed25519KeyPath = $(if ($env:NOTIPOP_ED25519_KEY_PATH) { $env:NOTIPOP_ED25519_KEY_PATH } else { Join-Path $env:USERPROFILE ".notipop-signing\ed25519.key" }),
    [string]$SlhDsaKeyPath = $(if ($env:NOTIPOP_SLHDSA_KEY_PATH) { $env:NOTIPOP_SLHDSA_KEY_PATH } else { Join-Path $env:USERPROFILE ".notipop-signing\slh-dsa-sha2-128s.key" }),

    [string]$Ed25519SignCmd = $env:NOTIPOP_ED25519_SIGN_CMD,
    [string]$SlhDsaSignCmd = $env:NOTIPOP_SLHDSA_SIGN_CMD
)

$ErrorActionPreference = "Stop"

Add-Type -TypeDefinition @"
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

public static class NotipopPathCanonicalizer {
    private const uint FILE_FLAG_BACKUP_SEMANTICS = 0x02000000;
    private const uint OPEN_EXISTING = 3;
    private const uint FILE_READ_ATTRIBUTES = 0x0080;

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern SafeFileHandle CreateFileW(
        string lpFileName, uint dwDesiredAccess, FileShare dwShareMode,
        IntPtr lpSecurityAttributes, uint dwCreationDisposition,
        uint dwFlagsAndAttributes, IntPtr hTemplateFile);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern uint GetFinalPathNameByHandleW(
        SafeFileHandle hFile, StringBuilder lpszFilePath, uint cchFilePath, uint dwFlags);

    public static string GetFinalPath(string path) {
        using (SafeFileHandle h = CreateFileW(path, FILE_READ_ATTRIBUTES,
            FileShare.ReadWrite | FileShare.Delete, IntPtr.Zero, OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS, IntPtr.Zero)) {
            if (h.IsInvalid) {
                throw new IOException("CreateFileW failed for " + path + " (win32=" + Marshal.GetLastWin32Error() + ")");
            }
            StringBuilder sb = new StringBuilder(1024);
            uint len = GetFinalPathNameByHandleW(h, sb, (uint)sb.Capacity, 0);
            if (len == 0) {
                throw new IOException("GetFinalPathNameByHandleW failed for " + path + " (win32=" + Marshal.GetLastWin32Error() + ")");
            }
            if (len >= sb.Capacity) {
                sb = new StringBuilder((int)len + 4);
                len = GetFinalPathNameByHandleW(h, sb, (uint)sb.Capacity, 0);
                if (len == 0 || len >= sb.Capacity) {
                    throw new IOException("GetFinalPathNameByHandleW overflow for " + path);
                }
            }
            return sb.ToString();
        }
    }
}
"@

$repoRootRaw = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$repoFinal = ([NotipopPathCanonicalizer]::GetFinalPath($repoRootRaw)).TrimEnd('\', '/') + '\'

function Assert-KeyOutsideRepo([string]$Label, [string]$KeyPath) {
    if ([string]::IsNullOrWhiteSpace($KeyPath)) {
        throw "$Label key path is empty."
    }
    if ($KeyPath.StartsWith('\\') -or $KeyPath -match '^[A-Za-z]+::') {
        throw "REFUSED: $Label private key path must be a plain local drive path ($KeyPath)."
    }
    $full = [System.IO.Path]::GetFullPath($KeyPath)
    if (-not (Test-Path -LiteralPath $full -PathType Leaf)) {
        throw "Missing $Label private key file: $full"
    }
    $item = Get-Item -LiteralPath $full -Force
    if ($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
        throw "REFUSED: $Label private key path must not be a symlink/reparse point ($full)."
    }
    $parent = $item.Directory
    while ($null -ne $parent) {
        if ($parent.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
            throw "REFUSED: $Label private key directory must not traverse a symlink/reparse point ($($parent.FullName))."
        }
        $parent = $parent.Parent
    }
    $keyFinal = [NotipopPathCanonicalizer]::GetFinalPath($full)
    if ($keyFinal.StartsWith($repoFinal, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "REFUSED: $Label private key resolves inside the repository working tree ($keyFinal). Move it to e.g. $env:USERPROFILE\.notipop-signing\"
    }
    return $full
}

function Assert-SafeShellPath([string]$Label, [string]$Value) {
    if ($Value -match '["%&|<>^!()\r\n]') {
        throw "REFUSED: $Label path contains unsafe shell metacharacters: $Value"
    }
}

if (-not (Test-Path -LiteralPath $SumsPath -PathType Leaf)) {
    throw "Missing checksum manifest: $SumsPath"
}
$resolvedSums = (Resolve-Path -LiteralPath $SumsPath).Path
$edKey = Assert-KeyOutsideRepo "Ed25519" $Ed25519KeyPath
$pqKey = Assert-KeyOutsideRepo "SLH-DSA-SHA2-128s" $SlhDsaKeyPath

$defaultSignerPy = Join-Path $PSScriptRoot "offline-signer.py"
if ([string]::IsNullOrWhiteSpace($Ed25519SignCmd) -and (Test-Path -LiteralPath $defaultSignerPy -PathType Leaf)) {
    $resolvedSignerPy = (Resolve-Path -LiteralPath $defaultSignerPy).Path
    $Ed25519SignCmd = "python `"$resolvedSignerPy`" sign-ed25519 --key {key} --in {in} --out {out} --repo-root `"$repoRootRaw`""
}
if ([string]::IsNullOrWhiteSpace($SlhDsaSignCmd) -and (Test-Path -LiteralPath $defaultSignerPy -PathType Leaf)) {
    $resolvedSignerPy = (Resolve-Path -LiteralPath $defaultSignerPy).Path
    $SlhDsaSignCmd = "python `"$resolvedSignerPy`" sign-slhdsa --key {key} --in {in} --out {out} --repo-root `"$repoRootRaw`""
}

if ([string]::IsNullOrWhiteSpace($Ed25519SignCmd) -or [string]::IsNullOrWhiteSpace($SlhDsaSignCmd)) {
    throw @"
Offline signer commands are required:
  - Set NOTIPOP_ED25519_SIGN_CMD (placeholders: {key} {in} {out}; must write raw 64-byte or 128-hex RFC 8032 Ed25519 signature)
  - Set NOTIPOP_SLHDSA_SIGN_CMD  (placeholders: {key} {in} {out}; must write raw 7856-byte FIPS 205 SLH-DSA-SHA2-128s pure signature, ctx="")
"@
}

$sigOut = "$resolvedSums.sig"
$pqOut = "$resolvedSums.slhdsa"
# Remove any prior signatures so a no-op signer exiting 0 cannot reuse stale outputs.
if (Test-Path -LiteralPath $sigOut) { Remove-Item -Force -LiteralPath $sigOut }
if (Test-Path -LiteralPath $pqOut) { Remove-Item -Force -LiteralPath $pqOut }

function Invoke-SignerTemplate([string]$Label, [string]$Template, [string]$KeyFile, [string]$InFile, [string]$OutFile) {
    Assert-SafeShellPath "$Label key" $KeyFile
    Assert-SafeShellPath "$Label input" $InFile
    Assert-SafeShellPath "$Label output" $OutFile
    $replacements = @{
        "{key}" = "`"$KeyFile`""
        "{in}"  = "`"$InFile`""
        "{out}" = "`"$OutFile`""
    }
    # Single-pass substitution prevents one substituted path from re-matching another placeholder.
    $cmdLine = [regex]::Replace($Template, '\{(key|in|out)\}', {
        param($m)
        $replacements[$m.Value]
    })
    Write-Host "Running $Label signer..."
    $prevArgPass = $PSNativeCommandArgumentPassing
    $PSNativeCommandArgumentPassing = 'Legacy'
    try {
        cmd /d /s /c "`"$cmdLine`""
    }
    finally {
        $PSNativeCommandArgumentPassing = $prevArgPass
    }
    if ($LASTEXITCODE -ne 0) {
        throw "$Label signer failed with exit code $LASTEXITCODE"
    }
    if (-not (Test-Path -LiteralPath $OutFile -PathType Leaf)) {
        throw "$Label signer did not produce expected output: $OutFile"
    }
}

Write-Host "[sign 1/2] Ed25519 — enter your passphrase below (typing is hidden, nothing will appear):"
Invoke-SignerTemplate "Ed25519" $Ed25519SignCmd $edKey $resolvedSums $sigOut
Write-Host "[sign 2/2] SLH-DSA-SHA2-128s — enter your passphrase again below (typing is hidden; signing takes ~10-15s):"
Invoke-SignerTemplate "SLH-DSA-SHA2-128s" $SlhDsaSignCmd $pqKey $resolvedSums $pqOut

$edBytes = [System.IO.File]::ReadAllBytes($sigOut)
$edValid = ($edBytes.Length -eq 64)
if (-not $edValid) {
    $edText = ([System.Text.Encoding]::ASCII.GetString($edBytes)).Trim()
    $edValid = ($edText.Length -eq 128 -and $edText -match '^[0-9a-fA-F]{128}$')
}
if (-not $edValid) {
    throw "Unexpected Ed25519 signature format/length ($($edBytes.Length) bytes; expected raw 64 B or 128-char hex)."
}
$pqLen = (Get-Item -LiteralPath $pqOut).Length
if ($pqLen -ne 7856) {
    throw "Unexpected SLH-DSA-SHA2-128s signature length $pqLen bytes (expected exactly 7856 B raw)."
}

Write-Host "Hybrid signatures generated:"
Write-Host "  $sigOut ($($edBytes.Length) bytes)"
Write-Host "  $pqOut ($pqLen bytes)"
exit 0
