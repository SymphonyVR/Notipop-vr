use std::path::PathBuf;

fn main() {
    // Embed the Win32 MSIX sparse-package identity manifest when linking on MSVC Windows.
    // This allows the standalone binary to acquire Windows Package Identity after running
    // `packaging/windows/register-sparse-package.ps1`, which is required by WinRT
    // `UserNotificationListener`.
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    let manifest = PathBuf::from("packaging/windows/vr-notifications.exe.manifest");
    println!("cargo:rerun-if-changed={}", manifest.display());

    if target_os == "windows" && target_env == "msvc" && manifest.exists() {
        let abs = std::fs::canonicalize(&manifest).unwrap_or(manifest);
        // Strip extended-length `\\?\` prefix if canonicalize added one, because MSVC
        // link.exe /MANIFESTINPUT rejects `\\?\` paths on some Windows SDK versions.
        let raw = abs.to_string_lossy();
        let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        println!("cargo:rustc-link-arg-bin=vr-notifications=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bin=vr-notifications=/MANIFESTINPUT:{clean}");
    }
}
