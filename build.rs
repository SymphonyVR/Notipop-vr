use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    // Embed the Win32 MSIX sparse-package identity manifest and full Windows VERSIONINFO +
    // SteamVR icon resource when linking on MSVC Windows.
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    let manifest = PathBuf::from("packaging/windows/vr-notifications.exe.manifest");
    let icon = PathBuf::from("packaging/windows/notipop-vr.ico");
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rerun-if-changed={}", icon.display());
    println!("cargo:rerun-if-changed=Cargo.toml");

    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    // Write a valid PE Optional Header checksum (instead of 0x00000000).
    println!("cargo:rustc-link-arg-bin=notipop-vr=/RELEASE");

    if manifest.exists() {
        let abs = std::fs::canonicalize(&manifest).unwrap_or(manifest);
        // Strip extended-length `\\?\` prefix if canonicalize added one, because MSVC
        // link.exe /MANIFESTINPUT rejects `\\?\` paths on some Windows SDK versions.
        let raw = abs.to_string_lossy();
        let clean = clean_verbatim_path(&raw);
        println!("cargo:rustc-link-arg-bin=notipop-vr=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bin=notipop-vr=/MANIFESTINPUT:{clean}");
    }

    embed_version_and_icon_resource(&icon);
}

fn embed_version_and_icon_resource(icon_path: &Path) {
    let Some(rc_exe) = find_windows_rc_exe() else {
        println!("cargo:warning=Windows SDK rc.exe not found; skipping VERSIONINFO/icon embedding");
        return;
    };

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR set by cargo"));
    let pkg_ver = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_owned());
    let core_ver = pkg_ver.split(['-', '+']).next().unwrap_or("0.0.0");
    let mut parts = core_ver.split('.');
    let maj = parts.next().and_then(|p| p.parse::<u16>().ok()).unwrap_or(0);
    let min = parts.next().and_then(|p| p.parse::<u16>().ok()).unwrap_or(0);
    let pat = parts.next().and_then(|p| p.parse::<u16>().ok()).unwrap_or(0);
    let ver_comma = format!("{maj},{min},{pat},0");
    let ver_dot = format!("{maj}.{min}.{pat}.0");

    let mut rc_body = String::new();
    if icon_path.is_file() {
        let abs_ico = std::fs::canonicalize(icon_path).unwrap_or_else(|_| icon_path.to_path_buf());
        let raw_ico = abs_ico.to_string_lossy();
        let clean_ico = clean_verbatim_path(&raw_ico);
        let escaped_ico = clean_ico.replace('\\', "\\\\");
        rc_body.push_str(&format!("1 ICON \"{escaped_ico}\"\n\n"));
    }

    rc_body.push_str(&format!(
        r#"1 VERSIONINFO
FILEVERSION {ver_comma}
PRODUCTVERSION {ver_comma}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName", "SymphonyVR\0"
            VALUE "FileDescription", "Notipop-VR - Standalone SteamVR Notification Forwarder\0"
            VALUE "FileVersion", "{ver_dot}\0"
            VALUE "InternalName", "notipop-vr\0"
            VALUE "LegalCopyright", "Copyright (c) SymphonyVR (MIT OR Apache-2.0)\0"
            VALUE "OriginalFilename", "notipop-vr.exe\0"
            VALUE "ProductName", "Notipop-VR\0"
            VALUE "ProductVersion", "{pkg_ver}\0"
            VALUE "Comments", "https://github.com/SymphonyVR/Notipop-vr\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    ));

    let rc_file = out_dir.join("notipop_version.rc");
    let res_file = out_dir.join("notipop_version.res");
    std::fs::write(&rc_file, rc_body).expect("write notipop_version.rc");

    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/c")
        .arg("65001")
        .arg("/fo")
        .arg(&res_file)
        .arg(&rc_file)
        .status()
        .expect("invoke rc.exe");
    if !status.success() {
        panic!("rc.exe failed with status {status}");
    }
    println!("cargo:rustc-link-arg-bin=notipop-vr={}", res_file.display());
}

fn clean_verbatim_path(raw: &str) -> String {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(raw).to_owned()
    }
}

fn find_windows_rc_exe() -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("rc.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let pf_x86 = std::env::var_os("ProgramFiles(x86)")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"));
    let kits_bin = pf_x86.join("Windows Kits").join("10").join("bin");
    let Ok(entries) = std::fs::read_dir(kits_bin) else {
        return None;
    };
    let mut best: Option<((u32, u32, u32, u32), PathBuf)> = None;
    for entry in entries.flatten() {
        let ver_name = entry.file_name();
        let ver_str = ver_name.to_string_lossy();
        let mut nums = ver_str.split('.').map(|s| s.parse::<u32>().ok());
        let (Some(Some(a)), Some(Some(b)), Some(Some(c)), Some(Some(d))) =
            (nums.next(), nums.next(), nums.next(), nums.next())
        else {
            continue;
        };
        let rc = entry.path().join("x64").join("rc.exe");
        if rc.is_file() {
            let key = (a, b, c, d);
            if best.as_ref().is_none_or(|(bk, _)| key > *bk) {
                best = Some((key, rc));
            }
        }
    }
    best.map(|(_, p)| p)
}
