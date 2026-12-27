<#
.SYNOPSIS
    Create the offline signing directory and generate hybrid Ed25519 + SLH-DSA-SHA2-128s keys
    LOCALLY in your own terminal (never printed or sent to chat).
.DESCRIPTION
    Creates `%USERPROFILE%\.notipop-signing` (or `-KeyDir`), locks NTFS permissions to the
    current Windows user only (`icacls`), verifies the directory is strictly OUTSIDE this git
    repository, invokes `packaging/offline-signer.py keygen`, and writes ONLY the public key
    Rust constants to `<KeyDir>\public-keys.rs.txt`.
#>
param(
    [string]$KeyDir = (Join-Path $env:USERPROFILE ".notipop-signing"),
    [switch]$Force
)

$ErrorActionPreference = "Stop"

Add-Type -TypeDefinition @"
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

public static class NotipopSetupPathCanonicalizer {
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

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$repoFinal = ([NotipopSetupPathCanonicalizer]::GetFinalPath($repoRoot)).TrimEnd('\', '/')
$repoPrefix = $repoFinal + '\'
$signerPy = (Resolve-Path (Join-Path $PSScriptRoot "offline-signer.py")).Path

if ([string]::IsNullOrWhiteSpace($KeyDir)) {
    throw "-KeyDir cannot be empty."
}
if ($KeyDir.StartsWith('\\') -or $KeyDir -match '^[A-Za-z]+::') {
    throw "REFUSED: -KeyDir must be a plain local drive path ($KeyDir)."
}
$fullDir = [System.IO.Path]::GetFullPath($KeyDir)

# Walk existing ancestors to reject symlinks/junctions and canonicalize via Win32 before mkdir/icacls.
$probe = $fullDir
while ($probe -and -not (Test-Path -LiteralPath $probe)) {
    $parent = [System.IO.Path]::GetDirectoryName($probe)
    if ($parent -eq $probe) { break }
    $probe = $parent
}
if (-not $probe -or -not (Test-Path -LiteralPath $probe)) {
    throw "REFUSED: Could not resolve any existing ancestor for -KeyDir ($fullDir)."
}
$walk = Get-Item -LiteralPath $probe -Force
while ($null -ne $walk) {
    if ($walk.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
        throw "REFUSED: -KeyDir must not traverse a symlink/reparse point ($($walk.FullName))."
    }
    $walk = $walk.Parent
}
$probeFinal = ([NotipopSetupPathCanonicalizer]::GetFinalPath($probe)).TrimEnd('\', '/')
$suffix = $fullDir.Substring($probe.TrimEnd('\', '/').Length).TrimStart('\', '/')
$candidateFinal = if ($suffix) { "$probeFinal\$suffix" } else { $probeFinal }
if ($candidateFinal.TrimEnd('\', '/').Equals($repoFinal, [System.StringComparison]::OrdinalIgnoreCase) -or
    $candidateFinal.StartsWith($repoPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "REFUSED: -KeyDir resolves inside the repository working tree ($candidateFinal)."
}

New-Item -ItemType Directory -Force -Path $fullDir | Out-Null
$dirFinal = ([NotipopSetupPathCanonicalizer]::GetFinalPath($fullDir)).TrimEnd('\', '/')
if ($dirFinal.Equals($repoFinal, [System.StringComparison]::OrdinalIgnoreCase) -or
    $dirFinal.StartsWith($repoPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "REFUSED: Created -KeyDir resolves inside the repository working tree ($dirFinal)."
}

# Restrict directory ACL to the current Windows user SID only (fail closed on error).
$currentSid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
icacls $fullDir /inheritance:r /grant:r "*${currentSid}:(OI)(CI)F" | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "icacls failed with exit code $LASTEXITCODE; refusing to generate keys with inherited ACLs."
}

$pyArgs = @($signerPy, "keygen", "--out-dir", $fullDir, "--repo-root", $repoRoot)
if ($Force) { $pyArgs += "--force" }
python @pyArgs
if ($LASTEXITCODE -ne 0) {
    throw "offline-signer.py keygen failed with exit code $LASTEXITCODE"
}

Write-Host ""
Write-Host "Next steps:"
Write-Host "  1. Open $fullDir\public-keys.rs.txt (PUBLIC keys only) and paste the two constants into src\updater.rs."
Write-Host "  2. Back up $fullDir\ed25519.key and $fullDir\slh-dsa-sha2-128s.key offline (e.g., encrypted USB)."
Write-Host "  3. To sign future releases in PowerShell:"
Write-Host "       `$env:NOTIPOP_ED25519_SIGN_CMD = 'python `"$signerPy`" sign-ed25519 --key {key} --in {in} --out {out} --repo-root `"$repoRoot`"'"
Write-Host "       `$env:NOTIPOP_SLHDSA_SIGN_CMD  = 'python `"$signerPy`" sign-slhdsa  --key {key} --in {in} --out {out} --repo-root `"$repoRoot`"'"
Write-Host "       .\packaging\package-release.ps1 -Sign"
exit 0
