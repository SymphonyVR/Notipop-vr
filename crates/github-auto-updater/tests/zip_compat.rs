//! Compatibility test verifying PowerShell 5.1 `Compress-Archive` ZIPs pass `zip_guard`.

use std::path::Path;

use github_auto_updater::zip_guard::validate_zip_archive;

#[test]
fn validates_optional_env_zip_archive() {
    let Ok(zip_path) = std::env::var("NOTIPOP_VERIFY_ZIP_PATH") else {
        return;
    };
    let path = Path::new(&zip_path);
    assert!(path.is_file(), "NOTIPOP_VERIFY_ZIP_PATH not found: {zip_path}");
    let entries = validate_zip_archive(path)
        .unwrap_or_else(|e| panic!("zip_guard rejected {zip_path}: {e}"));
    assert!(!entries.is_empty(), "zip archive must not be empty");
    println!("zip_guard accepted {} entries in {zip_path}", entries.len());
}
