//! Reusable, zero-dependency GitHub Releases auto-updater crate.
//!
//! Features:
//! - Checks GitHub Releases API (`GET /repos/<owner>/<repo>/releases/latest`) over TLS 1.2+
//!   using Windows WinHTTP with manual redirect validation and strict host allowlisting.
//! - Verifies downloaded `.zip` release archives (and extracted executables when listed)
//!   against `SHA256SUMS.txt` or GitHub's `asset.digest` using pure-Rust FIPS 180-4 SHA-256.
//! - Validates ZIP Central Directory entries against zip-slip, symlinks, encryption, duplicates,
//!   and decompression bombs before extracting with `%SystemRoot%\System32\tar.exe`.
//! - Atomically replaces the running Windows executable via a detached self-helper copy
//!   (`--apply-update`), preserving user `*.ron` config files and rolling back on error.

pub mod apply;
pub mod ed25519;
pub mod http;
pub mod json;
pub mod sha256;
pub mod sha512;
pub mod slh_dsa;
pub mod version;
pub mod zip_guard;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub use apply::{
    ApplyAuthPolicy, PendingUpdate, UPDATE_DIR_NAME, apply_staged_directory,
    check_pending_update, check_pending_update_verified, cleanup_old_backups,
    clear_pending_state, maybe_run_apply_helper_from_env,
    maybe_run_apply_helper_from_env_verified, read_pending_state, read_pending_state_verified,
    show_update_popup, spawn_update_helper, verify_pending_manifest, write_pending_proof_files,
    write_pending_state,
};
pub use ed25519::{parse_pubkey_hex, parse_signature_bytes, verify_ed25519};
pub use http::DEFAULT_ALLOWED_HOSTS;
pub use slh_dsa::verify_slh_dsa_sha2_128s;
use json::JsonValue;
pub use version::Version;

const MAX_API_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_SUMS_BYTES: usize = 256 * 1024;
const MAX_SIG_BYTES: usize = 4 * 1024;
const MAX_PQ_SIG_BYTES: usize = 16 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;

/// Static configuration describing which GitHub repository, release asset, and hybrid
/// classical + post-quantum supply-chain verification policy to enforce.
#[derive(Debug, Clone)]
pub struct UpdaterConfig {
    /// GitHub repository slug in `"owner/repo"` form.
    pub repo: String,
    /// Current running application version (`env!("CARGO_PKG_VERSION")`).
    pub current_version: String,
    /// Prefix and suffix matching the downloadable release ZIP asset
    /// (e.g. prefix `"notipop-vr-v"`, suffix `"-win64.zip"`).
    pub asset_prefix: String,
    pub asset_suffix: String,
    /// Checksum manifest filename in the same release (default `"SHA256SUMS.txt"`).
    pub checksums_asset_name: String,
    /// Detached Ed25519 signature filename over `SHA256SUMS.txt` (default `"SHA256SUMS.txt.sig"`).
    pub signature_asset_name: String,
    /// Detached FIPS 205 `SLH-DSA-SHA2-128s` post-quantum signature filename over
    /// `SHA256SUMS.txt` (default `"SHA256SUMS.txt.slhdsa"`).
    pub pq_signature_asset_name: String,
    /// Offline maintainer Ed25519 public key pinned in the binary.
    pub pinned_ed25519_pubkey: Option<[u8; 32]>,
    /// Offline maintainer FIPS 205 `SLH-DSA-SHA2-128s` public key pinned in the binary.
    pub pinned_slh_dsa_pubkey: Option<[u8; slh_dsa::PK_BYTES]>,
    /// When `true` (recommended for production), refuse any release without a valid detached
    /// Ed25519 signature matching `pinned_ed25519_pubkey` (fails closed if key is unset).
    pub require_signature: bool,
    /// When `true` (recommended for quantum-safe hybrid verification), refuse any release
    /// without a valid detached `SLH-DSA-SHA2-128s` signature matching `pinned_slh_dsa_pubkey`.
    pub require_pq_signature: bool,
    /// When `true`, require `SHA256SUMS.txt` to list the extracted executable hash as well as
    /// the release archive hash (defense against archive re-packing).
    pub require_exe_checksum: bool,
    /// Expected executable filename inside the release archive (e.g. `"notipop-vr.exe"`).
    pub exe_name: String,
    /// HTTP `User-Agent` header value sent to GitHub.
    pub user_agent: String,
    /// Allowlisted HTTPS hostnames permitted for API requests and redirects.
    pub allowed_hosts: Vec<&'static str>,
}

/// Metadata for a release asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
    /// Optional `"sha256:<hex>"` digest returned directly by GitHub's REST API.
    pub api_sha256: Option<String>,
}

/// Parsed GitHub Release summary returned by [`check_latest_release`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub version: Version,
    pub html_url: String,
    pub archive_asset: ReleaseAsset,
    pub checksums_asset: Option<ReleaseAsset>,
    pub signature_asset: Option<ReleaseAsset>,
    pub pq_signature_asset: Option<ReleaseAsset>,
}

/// Result of querying GitHub Releases for a newer version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    UpToDate { latest: Version },
    UpdateAvailable(Box<ReleaseInfo>),
}

/// Parse a `SHA256SUMS.txt` file into a map of `normalized_path -> lowercase_hex`.
/// Rejects duplicate normalized entries (fail-closed against manifest confusion).
pub fn parse_sha256sums_strict(contents: &str) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name_raw) = parts.next() else {
            continue;
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let name = name_raw.trim_start_matches('*').replace('\\', "/");
        if map.insert(name, hash.to_ascii_lowercase()).is_some() {
            return Err("duplicate entry in SHA256SUMS.txt".to_owned());
        }
    }
    Ok(map)
}

/// Convenience wrapper returning an empty map on duplicate entries (prefer [`parse_sha256sums_strict`]).
pub fn parse_sha256sums(contents: &str) -> BTreeMap<String, String> {
    parse_sha256sums_strict(contents).unwrap_or_default()
}

fn validate_repo_slug(repo: &str) -> Result<(), String> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| format!("invalid GitHub repo slug `{repo}` (expected owner/repo)"))?;
    let valid_part = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if name.contains('/') || !valid_part(owner) || !valid_part(name) {
        return Err(format!("invalid GitHub repo slug `{repo}`"));
    }
    Ok(())
}

/// Query GitHub's `/releases/latest` endpoint and compare against `cfg.current_version`.
pub fn check_latest_release(cfg: &UpdaterConfig) -> Result<CheckOutcome, String> {
    validate_repo_slug(&cfg.repo)?;
    let current = Version::parse(&cfg.current_version)
        .ok_or_else(|| format!("invalid current version `{}`", cfg.current_version))?;
    let api_url = format!("https://api.github.com/repos/{}/releases/latest", cfg.repo);
    let headers = "Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28\r\n";
    let body = http::get_bytes(
        &api_url,
        &cfg.user_agent,
        headers,
        &cfg.allowed_hosts,
        MAX_API_JSON_BYTES,
    )?;
    let text = std::str::from_utf8(&body)
        .map_err(|_| "GitHub API response was not valid UTF-8".to_owned())?;
    let release = parse_latest_release_json(text, cfg)?;
    if release.version > current {
        Ok(CheckOutcome::UpdateAvailable(Box::new(release)))
    } else {
        Ok(CheckOutcome::UpToDate {
            latest: release.version,
        })
    }
}

/// Pure JSON parser for GitHub's `/releases/latest` payload (unit-testable offline).
pub fn parse_latest_release_json(
    json_text: &str,
    cfg: &UpdaterConfig,
) -> Result<ReleaseInfo, String> {
    let root = json::parse_json(json_text)?;
    if root.get("draft").and_then(JsonValue::as_bool) == Some(true) {
        return Err("latest release is a draft".to_owned());
    }
    if root.get("prerelease").and_then(JsonValue::as_bool) == Some(true) {
        return Err("latest release is a prerelease".to_owned());
    }
    let tag_name = root
        .get("tag_name")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "release JSON missing tag_name".to_owned())?
        .to_owned();
    let version =
        Version::parse(&tag_name).ok_or_else(|| format!("invalid release tag `{tag_name}`"))?;
    let html_url = root
        .get("html_url")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_owned();
    let assets_json = root
        .get("assets")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "release JSON missing assets array".to_owned())?;

    // Exact repo + tag URL prefix prevents API tampering from pulling assets from another repo or tag.
    let expected_url_prefix = format!(
        "https://github.com/{}/releases/download/{tag_name}/",
        cfg.repo
    );

    let expected_archive_name = format!("{}{version}{}", cfg.asset_prefix, cfg.asset_suffix);
    let mut archive_asset = None;
    let mut checksums_asset = None;
    let mut signature_asset = None;
    let mut pq_signature_asset = None;
    for item in assets_json {
        let Some(name) = item.get("name").and_then(JsonValue::as_str) else {
            continue;
        };
        let Some(url) = item.get("browser_download_url").and_then(JsonValue::as_str) else {
            continue;
        };
        let expected_url = format!("{expected_url_prefix}{name}");
        if url != expected_url || name.contains("..") || name.contains('/') || name.contains('\\') {
            continue;
        }
        let size = item.get("size").and_then(JsonValue::as_u64).unwrap_or(0);
        let api_sha256 = item
            .get("digest")
            .and_then(JsonValue::as_str)
            .and_then(|d| d.strip_prefix("sha256:"))
            .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|h| h.to_ascii_lowercase());

        let asset = ReleaseAsset {
            name: name.to_owned(),
            download_url: url.to_owned(),
            size,
            api_sha256,
        };
        if name == cfg.checksums_asset_name {
            checksums_asset = Some(asset);
        } else if name == cfg.signature_asset_name {
            signature_asset = Some(asset);
        } else if name == cfg.pq_signature_asset_name {
            pq_signature_asset = Some(asset);
        } else if name == expected_archive_name {
            archive_asset = Some(asset);
        }
    }

    let archive_asset = archive_asset.ok_or_else(|| {
        format!(
            "release {tag_name} has no matching asset ({}*{})",
            cfg.asset_prefix, cfg.asset_suffix
        )
    })?;

    Ok(ReleaseInfo {
        tag_name,
        version,
        html_url,
        archive_asset,
        checksums_asset,
        signature_asset,
        pq_signature_asset,
    })
}

/// Download `release`, enforce anti-downgrade, pinned Ed25519 signature verification over
/// `SHA256SUMS.txt` (when required/configured), strict SHA-256 checks on both archive and
/// extracted executable, ZIP safety checks, extraction, and atomic `pending.state` write.
pub fn download_and_stage_release<F>(
    cfg: &UpdaterConfig,
    current_exe: &Path,
    release: &ReleaseInfo,
    mut on_progress: F,
) -> Result<PendingUpdate, String>
where
    F: FnMut(u8),
{
    // 0. Anti-downgrade check (defense against replayed older releases).
    let current_ver = Version::parse(&cfg.current_version)
        .ok_or_else(|| format!("invalid current version `{}`", cfg.current_version))?;
    if release.version <= current_ver {
        return Err(format!(
            "refusing downgrade or same-version update ({} <= {})",
            release.version, current_ver
        ));
    }

    // Require archive asset name to embed the exact release version (binds signed manifest to tag).
    let expected_ver_str = release.version.to_string();
    let expected_archive_name = format!("{}{expected_ver_str}{}", cfg.asset_prefix, cfg.asset_suffix);
    if release.archive_asset.name != expected_archive_name {
        return Err(format!(
            "refusing unexpected archive asset name `{}` (expected `{expected_archive_name}`)",
            release.archive_asset.name
        ));
    }

    // Fail closed if required classical or post-quantum signing keys are not pinned.
    if cfg.require_signature && cfg.pinned_ed25519_pubkey.is_none() {
        return Err("Ed25519 signing key is not pinned (fail-closed)".to_owned());
    }
    if cfg.require_pq_signature && cfg.pinned_slh_dsa_pubkey.is_none() {
        return Err("SLH-DSA post-quantum signing key is not pinned (fail-closed)".to_owned());
    }

    let target_dir = current_exe
        .parent()
        .ok_or_else(|| "current executable has no parent directory".to_owned())?;
    apply::ensure_dir_writable(target_dir)?;

    let update_dir = target_dir.join(UPDATE_DIR_NAME);
    fs::create_dir_all(&update_dir)
        .map_err(|e| format!("failed creating update dir: {e}"))?;
    if apply::is_reparse_point(&update_dir) {
        return Err("update directory cannot be a reparse point".to_owned());
    }

    // 1. Fetch SHA256SUMS.txt and verify BOTH classical Ed25519 AND post-quantum SLH-DSA-SHA2-128s
    //    signatures (when configured/required) BEFORE trusting any hashes.
    let sums_bytes = if let Some(ref sums_asset) = release.checksums_asset {
        Some(http::get_bytes(
            &sums_asset.download_url,
            &cfg.user_agent,
            "",
            &cfg.allowed_hosts,
            MAX_SUMS_BYTES,
        )?)
    } else {
        None
    };

    let mut verified_ed_sig_bytes: Option<Vec<u8>> = None;
    if cfg.require_signature || cfg.pinned_ed25519_pubkey.is_some() {
        let pubkey = cfg
            .pinned_ed25519_pubkey
            .ok_or_else(|| "Ed25519 signing key is not pinned".to_owned())?;
        let raw_sums = sums_bytes
            .as_deref()
            .ok_or_else(|| format!("release is missing `{}`", cfg.checksums_asset_name))?;
        let sig_asset = release
            .signature_asset
            .as_ref()
            .ok_or_else(|| format!("release is missing `{}` signature", cfg.signature_asset_name))?;
        let raw_sig_bytes = http::get_bytes(
            &sig_asset.download_url,
            &cfg.user_agent,
            "",
            &cfg.allowed_hosts,
            MAX_SIG_BYTES,
        )?;
        let sig = ed25519::parse_signature_bytes(&raw_sig_bytes)
            .ok_or_else(|| "invalid Ed25519 signature file format".to_owned())?;
        if !ed25519::verify_ed25519(&pubkey, raw_sums, &sig) {
            return Err("Ed25519 signature verification FAILED on SHA256SUMS.txt".to_owned());
        }
        verified_ed_sig_bytes = Some(raw_sig_bytes);
    }

    let mut verified_pq_sig_bytes: Option<Vec<u8>> = None;
    if cfg.require_pq_signature || cfg.pinned_slh_dsa_pubkey.is_some() {
        let pq_pubkey = cfg
            .pinned_slh_dsa_pubkey
            .ok_or_else(|| "SLH-DSA post-quantum signing key is not pinned".to_owned())?;
        let raw_sums = sums_bytes
            .as_deref()
            .ok_or_else(|| format!("release is missing `{}`", cfg.checksums_asset_name))?;
        let pq_sig_asset = release.pq_signature_asset.as_ref().ok_or_else(|| {
            format!(
                "release is missing post-quantum `{}` signature",
                cfg.pq_signature_asset_name
            )
        })?;
        let raw_pq_sig = http::get_bytes(
            &pq_sig_asset.download_url,
            &cfg.user_agent,
            "",
            &cfg.allowed_hosts,
            MAX_PQ_SIG_BYTES,
        )?;
        let pq_sig = slh_dsa::parse_signature_bytes(&raw_pq_sig)
            .ok_or_else(|| "invalid SLH-DSA-SHA2-128s signature file format".to_owned())?;
        if !slh_dsa::verify_slh_dsa_sha2_128s(&pq_pubkey, raw_sums, b"", &pq_sig) {
            return Err(
                "SLH-DSA-SHA2-128s post-quantum signature verification FAILED on SHA256SUMS.txt"
                    .to_owned(),
            );
        }
        verified_pq_sig_bytes = Some(raw_pq_sig);
    }

    let sums_map = if let Some(ref bytes) = sums_bytes {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| "SHA256SUMS.txt was not valid UTF-8".to_owned())?;
        parse_sha256sums_strict(text)?
    } else {
        BTreeMap::new()
    };

    let require_any_sig = cfg.require_signature || cfg.require_pq_signature;
    let expected_zip_hash = sums_map
        .get(&release.archive_asset.name)
        .cloned()
        .or_else(|| {
            (!require_any_sig)
                .then(|| release.archive_asset.api_sha256.clone())
                .flatten()
        })
        .ok_or_else(|| {
            format!(
                "refusing unverified update: no trusted SHA-256 checksum found for {}",
                release.archive_asset.name
            )
        })?;

    // 2. Download archive to staging directory with throttled percent callbacks.
    let zip_path = update_dir.join(&release.archive_asset.name);
    let mut last_reported_pct: u8 = 255;
    let total_hint = (release.archive_asset.size > 0).then_some(release.archive_asset.size);
    http::download_to_file(
        &release.archive_asset.download_url,
        &zip_path,
        &cfg.user_agent,
        &cfg.allowed_hosts,
        MAX_ARCHIVE_BYTES,
        |done, header_total| {
            let denom = header_total.or(total_hint).unwrap_or(0);
            if let Some(pct) = done.saturating_mul(100).checked_div(denom) {
                let pct = pct.min(100) as u8;
                if last_reported_pct == 255 || pct == 100 || pct >= last_reported_pct.saturating_add(5)
                {
                    last_reported_pct = pct;
                    on_progress(pct);
                }
            }
        },
    )?;

    // 3. Verify archive SHA-256 digest.
    let actual_zip_hash = sha256::sha256_file_hex(&zip_path)
        .map_err(|e| format!("failed hashing downloaded archive: {e}"))?;
    if !sha256::hashes_match(&expected_zip_hash, &actual_zip_hash) {
        let _ = fs::remove_file(&zip_path);
        return Err("downloaded archive SHA-256 verification FAILED".to_owned());
    }

    // 4. Validate ZIP Central Directory and extract securely.
    let extract_dir = update_dir.join(format!("staged-{}", release.version));
    if let Err(err) = apply::extract_zip_secure(&zip_path, &extract_dir) {
        let _ = fs::remove_file(&zip_path);
        let _ = fs::remove_dir_all(&extract_dir);
        return Err(err);
    }

    // Retain the verified release archive as `pending.zip` when signatures are required so the
    // detached `--apply-update` helper re-hashes and fresh-extracts it inside the apply boundary
    // (prevents sibling-DLL sideloading into `staged_dir`).
    let pending_zip_path = update_dir.join(apply::PENDING_ARCHIVE_FILE_NAME);
    let keep_archive = require_any_sig
        || cfg.pinned_ed25519_pubkey.is_some()
        || cfg.pinned_slh_dsa_pubkey.is_some();
    if keep_archive {
        if apply::is_reparse_point(&pending_zip_path) {
            let _ = fs::remove_file(&zip_path);
            let _ = fs::remove_dir_all(&extract_dir);
            return Err("pending archive path cannot be a reparse point".to_owned());
        }
        let _ = fs::remove_file(&pending_zip_path);
        if let Err(e) = fs::rename(&zip_path, &pending_zip_path) {
            let _ = fs::remove_file(&zip_path);
            let _ = fs::remove_dir_all(&extract_dir);
            return Err(format!("failed persisting verified archive: {e}"));
        }
    } else {
        let _ = fs::remove_file(&zip_path);
    }

    let staged_root = resolve_staged_root(&extract_dir, &cfg.exe_name).ok_or_else(|| {
        let _ = fs::remove_dir_all(&extract_dir);
        let _ = fs::remove_file(&pending_zip_path);
        format!("extracted update archive does not contain `{}`", cfg.exe_name)
    })?;

    // 5. Verify extracted executable SHA-256 strictly (exact root or single wrapper subdir).
    let actual_exe_hash = sha256::sha256_file_hex(&staged_root.join(&cfg.exe_name)).map_err(|e| {
        let _ = fs::remove_dir_all(&extract_dir);
        let _ = fs::remove_file(&pending_zip_path);
        format!("failed hashing extracted executable: {e}")
    })?;
    let expected_exe_hash = sums_map.get(&cfg.exe_name).map(String::as_str).or_else(|| {
        let wrapper_prefix = release
            .archive_asset
            .name
            .strip_suffix(".zip")
            .unwrap_or(&release.archive_asset.name);
        let nested_key = format!("{wrapper_prefix}/{}", cfg.exe_name);
        sums_map.get(&nested_key).map(String::as_str)
    });
    match expected_exe_hash {
        Some(expected) => {
            if !sha256::hashes_match(expected, &actual_exe_hash) {
                let _ = fs::remove_dir_all(&extract_dir);
                let _ = fs::remove_file(&pending_zip_path);
                return Err("extracted executable SHA-256 verification FAILED".to_owned());
            }
        }
        None if cfg.require_exe_checksum => {
            let _ = fs::remove_dir_all(&extract_dir);
            let _ = fs::remove_file(&pending_zip_path);
            return Err(format!(
                "refusing update: SHA256SUMS.txt does not list `{}`",
                cfg.exe_name
            ));
        }
        None => {}
    }

    // Persist verified manifest + detached signatures BEFORE committing `pending.state` so
    // startup and the detached `--apply-update` helper re-verify them from scratch.
    if let Err(err) = apply::write_pending_proof_files(
        &update_dir,
        sums_bytes.as_deref(),
        verified_ed_sig_bytes.as_deref(),
        verified_pq_sig_bytes.as_deref(),
    ) {
        let _ = fs::remove_dir_all(&extract_dir);
        let _ = fs::remove_file(&pending_zip_path);
        return Err(err);
    }
    let pending = PendingUpdate {
        version: release.version.to_string(),
        staged_dir: staged_root,
        exe_name: cfg.exe_name.clone(),
        exe_sha256: actual_exe_hash,
        archive_name: Some(release.archive_asset.name.clone()),
    };
    if let Err(err) = write_pending_state(&update_dir, &pending) {
        clear_pending_state(&update_dir);
        let _ = fs::remove_dir_all(&extract_dir);
        return Err(err);
    }
    on_progress(100);
    Ok(pending)
}

pub(crate) fn resolve_staged_root(extract_dir: &Path, exe_name: &str) -> Option<PathBuf> {
    if extract_dir.join(exe_name).is_file() {
        return Some(extract_dir.to_path_buf());
    }
    let mut dirs = Vec::new();
    for entry in fs::read_dir(extract_dir).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            dirs.push(path);
        }
    }
    if dirs.len() == 1 && dirs[0].join(exe_name).is_file() {
        return Some(dirs.remove(0));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> UpdaterConfig {
        UpdaterConfig {
            repo: "SymphonyVR/OVR-Notification-System".to_owned(),
            current_version: "0.3.0".to_owned(),
            asset_prefix: "notipop-vr-v".to_owned(),
            asset_suffix: "-win64.zip".to_owned(),
            checksums_asset_name: "SHA256SUMS.txt".to_owned(),
            signature_asset_name: "SHA256SUMS.txt.sig".to_owned(),
            pq_signature_asset_name: "SHA256SUMS.txt.slhdsa".to_owned(),
            pinned_ed25519_pubkey: None,
            pinned_slh_dsa_pubkey: None,
            require_signature: true,
            require_pq_signature: true,
            require_exe_checksum: true,
            exe_name: "notipop-vr.exe".to_owned(),
            user_agent: "notipop-vr-test/0.3.0".to_owned(),
            allowed_hosts: DEFAULT_ALLOWED_HOSTS.to_vec(),
        }
    }

    #[test]
    fn parses_release_json_and_sha256sums() {
        let json = r#"{
            "tag_name": "v0.3.1",
            "draft": false,
            "prerelease": false,
            "html_url": "https://github.com/SymphonyVR/OVR-Notification-System/releases/tag/v0.3.1",
            "assets": [
                {
                    "name": "notipop-vr-v0.3.1-win64.zip",
                    "browser_download_url": "https://github.com/SymphonyVR/OVR-Notification-System/releases/download/v0.3.1/notipop-vr-v0.3.1-win64.zip",
                    "size": 9000000,
                    "digest": "sha256:52010688bd9c0c76577dc513e11f6a5a41a526962d7b27e318731a290e294091"
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/SymphonyVR/OVR-Notification-System/releases/download/v0.3.1/SHA256SUMS.txt",
                    "size": 200
                }
            ]
        }"#;
        let info = parse_latest_release_json(json, &test_cfg()).expect("parse release");
        assert_eq!(info.version, Version::parse("0.3.1").unwrap());
        assert_eq!(info.archive_asset.name, "notipop-vr-v0.3.1-win64.zip");
        assert!(info.checksums_asset.is_some());
        assert!(info.archive_asset.api_sha256.is_some());

        let sums = parse_sha256sums(
            "52010688bd9c0c76577dc513e11f6a5a41a526962d7b27e318731a290e294091  notipop-vr-v0.3.1-win64.zip\n\
             a4ba985a3e62b784547c6eb4c0fc67e4001d26c4c637e6873279fa97b3d94cc4 *notipop-vr-v0.3.1-win64/notipop-vr.exe\n",
        );
        assert_eq!(
            sums.get("notipop-vr-v0.3.1-win64.zip").map(String::as_str),
            Some("52010688bd9c0c76577dc513e11f6a5a41a526962d7b27e318731a290e294091")
        );
        assert_eq!(
            sums.get("notipop-vr-v0.3.1-win64/notipop-vr.exe")
                .map(String::as_str),
            Some("a4ba985a3e62b784547c6eb4c0fc67e4001d26c4c637e6873279fa97b3d94cc4")
        );
    }
}
