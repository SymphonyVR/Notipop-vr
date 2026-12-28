//! Staged update state persistence, safe Windows NTFS rename-in-place replacement, old-backup
//! cleanup, and native timed Windows popup notification.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::version::Version;

pub const UPDATE_DIR_NAME: &str = "pending-update";
const PENDING_FILE_NAME: &str = "pending.state";
pub const PENDING_SUMS_FILE_NAME: &str = "pending.sums";
pub const PENDING_SIG_FILE_NAME: &str = "pending.sig";
pub const PENDING_SLHDSA_FILE_NAME: &str = "pending.slhdsa";
pub const PENDING_ARCHIVE_FILE_NAME: &str = "pending.zip";
const MAX_PENDING_STATE_BYTES: usize = 16 * 1024;
const MAX_PROOF_SUMS_BYTES: usize = 256 * 1024;
const MAX_PROOF_SIG_BYTES: usize = 4 * 1024;
const MAX_PROOF_PQ_SIG_BYTES: usize = 16 * 1024;
const MAX_PENDING_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;

/// Cryptographic policy enforced when verifying a persisted pending update at startup and
/// immediately before in-place replacement (defense against local staging tampering).
#[derive(Debug, Clone, Copy)]
pub struct ApplyAuthPolicy<'a> {
    pub ed25519_pubkey: Option<&'a [u8; 32]>,
    pub slh_dsa_pubkey: Option<&'a [u8; crate::slh_dsa::PK_BYTES]>,
    pub require_ed25519: bool,
    pub require_slh_dsa: bool,
    pub require_exe_checksum: bool,
    /// When set, pin `pending.exe_name` strictly to this executable filename (prevents
    /// substituting `exe_name = archive_name` to validate the ZIP entry instead of the exe).
    pub expected_exe_name: Option<&'a str>,
    /// When both are set, bind `pending.archive_name` strictly to
    /// `"{asset_prefix}{pending.version}{asset_suffix}"` (prevents signed manifest replay).
    pub asset_prefix: Option<&'a str>,
    pub asset_suffix: Option<&'a str>,
    /// When set, enforce strict anti-downgrade (`pending.version > current_version`) at apply time.
    pub current_version: Option<&'a str>,
}

/// Metadata persisted when an update archive has been downloaded, cryptographically verified,
/// and extracted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUpdate {
    pub version: String,
    pub staged_dir: PathBuf,
    pub exe_name: String,
    /// Expected lowercase SHA-256 hex digest of `staged_dir/exe_name` re-checked immediately
    /// before replacing the live binary (TOCTOU defense).
    pub exe_sha256: String,
    /// Release archive filename used to bind `pending.sums` (`<archive_stem>/<exe_name>`)
    /// and verify anti-replay version binding at apply time.
    pub archive_name: Option<String>,
}

/// Directory storing staging files and update state next to the executable.
pub fn update_dir_for_exe(exe_path: &Path) -> Result<PathBuf, String> {
    let dir = exe_path
        .parent()
        .ok_or_else(|| "executable path has no parent directory".to_owned())?;
    Ok(dir.join(UPDATE_DIR_NAME))
}

/// Validate that `name` is a plain single filename (no separators, traversal, drives, or control chars).
pub fn validate_plain_filename(name: &str) -> Result<(), String> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(format!("invalid filename `{name}`"));
    }
    if name.bytes().any(|b| {
        b < 0x20
            || b == 0x7f
            || matches!(b, b'/' | b'\\' | b':' | b'<' | b'>' | b'"' | b'|' | b'?' | b'*')
    }) {
        return Err(format!("unsafe character in filename `{name}`"));
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err(format!("trailing dot/space in filename `{name}`"));
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return Err(format!("reserved Windows device name `{name}`"));
    }
    Ok(())
}

/// Validate a version string contains only safe SemVer characters (prevents state-file injection).
pub fn validate_version_str(ver: &str) -> Result<(), String> {
    if Version::parse(ver).is_none()
        || ver.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(format!("invalid version string `{ver}`"));
    }
    Ok(())
}

/// Write `pending.state` atomically so `NextStartup` mode survives crashes cleanly.
pub fn write_pending_state(update_dir: &Path, pending: &PendingUpdate) -> Result<(), String> {
    validate_version_str(&pending.version)?;
    validate_plain_filename(&pending.exe_name)?;
    if !crate::sha256::hashes_match(&pending.exe_sha256, &pending.exe_sha256) {
        return Err("invalid exe_sha256 hex digest".to_owned());
    }
    let staged_str = pending.staged_dir.to_string_lossy();
    if staged_str.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("invalid control character in staged_dir".to_owned());
    }
    if let Some(ref archive_name) = pending.archive_name {
        validate_plain_filename(archive_name)?;
    }
    fs::create_dir_all(update_dir)
        .map_err(|e| format!("failed creating update dir {}: {e}", update_dir.display()))?;
    if is_reparse_point(update_dir) {
        return Err("update directory cannot be a reparse point".to_owned());
    }
    let mut body = format!(
        "version={}\nstaged_dir={}\nexe_name={}\nexe_sha256={}\n",
        pending.version,
        pending.staged_dir.display(),
        pending.exe_name,
        pending.exe_sha256
    );
    if let Some(ref archive_name) = pending.archive_name {
        body.push_str(&format!("archive_name={archive_name}\n"));
    }
    let final_path = update_dir.join(PENDING_FILE_NAME);
    write_file_atomic(&final_path, body.as_bytes())
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    let mut tmp_os = path.as_os_str().to_owned();
    tmp_os.push(".tmp");
    let tmp = PathBuf::from(tmp_os);
    if is_reparse_point(&tmp) || is_reparse_point(path) {
        return Err(format!("refusing to write through reparse point: {}", path.display()));
    }
    let write_res = (|| -> Result<(), String> {
        let mut f = fs::File::create(&tmp)
            .map_err(|e| format!("failed creating {}: {e}", tmp.display()))?;
        f.write_all(bytes)
            .map_err(|e| format!("failed writing {}: {e}", tmp.display()))?;
        f.sync_all()
            .map_err(|e| format!("failed syncing {}: {e}", tmp.display()))?;
        drop(f);
        if is_reparse_point(path) {
            return Err(format!("refusing to replace reparse point: {}", path.display()));
        }
        fs::rename(&tmp, path)
            .map_err(|e| format!("failed committing {}: {e}", path.display()))?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

/// Atomically persist the signed manifest and detached signature files alongside `pending.state`
/// so startup and apply-time replacement can re-verify them from scratch against pinned public keys.
pub fn write_pending_proof_files(
    update_dir: &Path,
    sums: Option<&[u8]>,
    ed25519_sig: Option<&[u8]>,
    slh_dsa_sig: Option<&[u8]>,
) -> Result<(), String> {
    fs::create_dir_all(update_dir)
        .map_err(|e| format!("failed creating update dir {}: {e}", update_dir.display()))?;
    if is_reparse_point(update_dir) {
        return Err("update directory cannot be a reparse point".to_owned());
    }
    let sync_one = |name: &str, data: Option<&[u8]>| -> Result<(), String> {
        let path = update_dir.join(name);
        if let Some(bytes) = data {
            if is_reparse_point(&path) {
                return Err(format!("proof file cannot be a reparse point: {name}"));
            }
            write_file_atomic(&path, bytes)
        } else {
            let _ = fs::remove_file(&path);
            Ok(())
        }
    };
    sync_one(PENDING_SUMS_FILE_NAME, sums)?;
    sync_one(PENDING_SIG_FILE_NAME, ed25519_sig)?;
    sync_one(PENDING_SLHDSA_FILE_NAME, slh_dsa_sig)?;
    Ok(())
}

fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("missing proof file {}: {e}", path.display()))?;
    if !meta.is_file() || meta.file_type().is_symlink() || is_reparse_point(path) {
        return Err(format!("proof file is not a regular file: {}", path.display()));
    }
    let f = fs::File::open(path)
        .map_err(|e| format!("failed opening proof file {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    f.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed reading proof file {}: {e}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!("proof file exceeds size limit: {}", path.display()));
    }
    Ok(buf)
}

/// Re-verify a pending update's persisted `SHA256SUMS.txt` and detached classical + post-quantum
/// signatures against `auth`, confirming `pending.exe_sha256` and `pending.archive_name` are bound
/// to the signed manifest (fail closed on any missing or invalid proof).
pub fn verify_pending_manifest(
    update_dir: &Path,
    pending: &PendingUpdate,
    auth: &ApplyAuthPolicy<'_>,
) -> Result<(), String> {
    if is_reparse_point(update_dir) {
        return Err("update directory cannot be a reparse point".to_owned());
    }
    if auth.require_ed25519 && auth.ed25519_pubkey.is_none() {
        return Err("Ed25519 signing key is not pinned (fail-closed)".to_owned());
    }
    if auth.require_slh_dsa && auth.slh_dsa_pubkey.is_none() {
        return Err("SLH-DSA post-quantum signing key is not pinned (fail-closed)".to_owned());
    }
    validate_version_str(&pending.version)?;
    validate_plain_filename(&pending.exe_name)?;
    if let Some(expected_exe) = auth.expected_exe_name
        && pending.exe_name != expected_exe
    {
        return Err(format!(
            "pending exe_name `{}` does not match expected `{expected_exe}`",
            pending.exe_name
        ));
    }
    if pending.archive_name.as_deref() == Some(pending.exe_name.as_str()) {
        return Err("pending exe_name cannot equal archive_name".to_owned());
    }
    if let Some(cur_str) = auth.current_version {
        let cur_ver = Version::parse(cur_str)
            .ok_or_else(|| format!("invalid current version `{cur_str}` in auth policy"))?;
        let staged_ver = Version::parse(&pending.version)
            .ok_or_else(|| format!("invalid pending version `{}`", pending.version))?;
        if staged_ver <= cur_ver {
            return Err(format!(
                "refusing downgrade or same-version apply ({staged_ver} <= {cur_ver})"
            ));
        }
    }
    if let (Some(prefix), Some(suffix)) = (auth.asset_prefix, auth.asset_suffix) {
        let expected_archive = format!("{prefix}{}{suffix}", pending.version);
        if pending.archive_name.as_deref() != Some(expected_archive.as_str()) {
            return Err(format!(
                "pending archive name does not match expected `{expected_archive}`"
            ));
        }
    } else if let Some(ref archive_name) = pending.archive_name {
        validate_plain_filename(archive_name)?;
    }

    let check_ed = auth.require_ed25519 || auth.ed25519_pubkey.is_some();
    let check_pq = auth.require_slh_dsa || auth.slh_dsa_pubkey.is_some();
    if !check_ed && !check_pq && !auth.require_exe_checksum {
        return Ok(());
    }

    let raw_sums = read_bounded_regular_file(&update_dir.join(PENDING_SUMS_FILE_NAME), MAX_PROOF_SUMS_BYTES)?;
    if check_ed {
        let pk = auth
            .ed25519_pubkey
            .ok_or_else(|| "Ed25519 signing key is not pinned".to_owned())?;
        let raw_sig = read_bounded_regular_file(&update_dir.join(PENDING_SIG_FILE_NAME), MAX_PROOF_SIG_BYTES)?;
        let sig = crate::ed25519::parse_signature_bytes(&raw_sig)
            .ok_or_else(|| "invalid persisted Ed25519 signature format".to_owned())?;
        if !crate::ed25519::verify_ed25519(pk, &raw_sums, &sig) {
            return Err("Ed25519 signature verification FAILED on persisted manifest".to_owned());
        }
    }
    if check_pq {
        let pk = auth
            .slh_dsa_pubkey
            .ok_or_else(|| "SLH-DSA post-quantum signing key is not pinned".to_owned())?;
        let raw_pq_sig =
            read_bounded_regular_file(&update_dir.join(PENDING_SLHDSA_FILE_NAME), MAX_PROOF_PQ_SIG_BYTES)?;
        let sig = crate::slh_dsa::parse_signature_bytes(&raw_pq_sig)
            .ok_or_else(|| "invalid persisted SLH-DSA signature format".to_owned())?;
        if !crate::slh_dsa::verify_slh_dsa_sha2_128s(pk, &raw_sums, b"", &sig) {
            return Err(
                "SLH-DSA-SHA2-128s signature verification FAILED on persisted manifest".to_owned(),
            );
        }
    }

    let sums_text = std::str::from_utf8(&raw_sums)
        .map_err(|_| "persisted SHA256SUMS.txt is not valid UTF-8".to_owned())?;
    let sums_map = crate::parse_sha256sums_strict(sums_text)?;

    if (check_ed || check_pq)
        && let Some(ref archive_name) = pending.archive_name
    {
        let Some(expected_zip_hash) = sums_map.get(archive_name) else {
            return Err(format!(
                "persisted SHA256SUMS.txt does not list archive `{archive_name}`"
            ));
        };
        let archive_path = update_dir.join(PENDING_ARCHIVE_FILE_NAME);
        let meta = fs::symlink_metadata(&archive_path)
            .map_err(|e| format!("missing verified archive {}: {e}", archive_path.display()))?;
        if !meta.is_file() || meta.file_type().is_symlink() || is_reparse_point(&archive_path) {
            return Err("pending archive is not a regular file".to_owned());
        }
        if meta.len() > MAX_PENDING_ARCHIVE_BYTES {
            return Err("pending archive exceeds maximum allowed size".to_owned());
        }
        let actual_zip_hash = crate::sha256::sha256_file_hex(&archive_path)
            .map_err(|e| format!("failed hashing pending archive: {e}"))?;
        if !crate::sha256::hashes_match(expected_zip_hash, &actual_zip_hash) {
            return Err("pending archive SHA-256 does not match signed manifest".to_owned());
        }
    } else if check_ed || check_pq {
        return Err("pending update is missing archive_name for signed verification".to_owned());
    }

    let expected_exe_hash = sums_map.get(&pending.exe_name).map(String::as_str).or_else(|| {
        let archive_name = pending.archive_name.as_deref()?;
        let wrapper = archive_name.strip_suffix(".zip").unwrap_or(archive_name);
        let nested_key = format!("{wrapper}/{}", pending.exe_name);
        sums_map.get(&nested_key).map(String::as_str)
    });
    match expected_exe_hash {
        Some(expected) => {
            if !crate::sha256::hashes_match(expected, &pending.exe_sha256) {
                return Err("pending executable SHA-256 does not match signed manifest".to_owned());
            }
        }
        None if auth.require_exe_checksum => {
            return Err(format!(
                "persisted SHA256SUMS.txt does not list `{}`",
                pending.exe_name
            ));
        }
        None => {}
    }
    Ok(())
}

/// Confirm `staged_dir` exists inside `update_dir` without symlink/reparse escapes.
fn verify_staged_containment(update_dir: &Path, staged_dir: &Path) -> Result<PathBuf, String> {
    if is_reparse_point(update_dir) || is_reparse_point(staged_dir) {
        return Err("update/staged directory cannot be a reparse point".to_owned());
    }
    let canon_update = fs::canonicalize(update_dir)
        .map_err(|e| format!("failed resolving update dir: {e}"))?;
    let canon_staged = fs::canonicalize(staged_dir)
        .map_err(|e| format!("failed resolving staged dir: {e}"))?;
    if !canon_staged.starts_with(&canon_update) || canon_staged == canon_update {
        return Err("staged directory escapes update directory".to_owned());
    }
    verify_no_reparse_points(&canon_staged)?;
    Ok(canon_staged)
}

/// Load a persisted pending update if present, contained, reparse-free, and matching its recorded hash.
pub fn read_pending_state(update_dir: &Path) -> Option<PendingUpdate> {
    if is_reparse_point(update_dir) {
        return None;
    }
    let bytes = read_bounded_regular_file(
        &update_dir.join(PENDING_FILE_NAME),
        MAX_PENDING_STATE_BYTES,
    )
    .ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let mut version = None;
    let mut staged_dir = None;
    let mut exe_name = None;
    let mut exe_sha256 = None;
    let mut archive_name = None;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "version" => version = Some(v.trim().to_owned()),
                "staged_dir" => staged_dir = Some(PathBuf::from(v.trim())),
                "exe_name" => exe_name = Some(v.trim().to_owned()),
                "exe_sha256" => exe_sha256 = Some(v.trim().to_ascii_lowercase()),
                "archive_name" => archive_name = Some(v.trim().to_owned()),
                _ => {}
            }
        }
    }
    if let Some(ref name) = archive_name {
        validate_plain_filename(name).ok()?;
    }
    let pending = PendingUpdate {
        version: version?,
        staged_dir: staged_dir?,
        exe_name: exe_name?,
        exe_sha256: exe_sha256?,
        archive_name,
    };
    validate_version_str(&pending.version).ok()?;
    validate_plain_filename(&pending.exe_name).ok()?;
    if !crate::sha256::hashes_match(&pending.exe_sha256, &pending.exe_sha256) {
        return None;
    }
    let canon_staged = verify_staged_containment(update_dir, &pending.staged_dir).ok()?;
    let exe_path = canon_staged.join(&pending.exe_name);
    if !exe_path.is_file() {
        return None;
    }
    // Reject tampered/corrupted staged executables (fail closed before prompting or applying).
    let actual_exe_hash = crate::sha256::sha256_file_hex(&exe_path).ok()?;
    if !crate::sha256::hashes_match(&pending.exe_sha256, &actual_exe_hash) {
        return None;
    }
    Some(PendingUpdate {
        staged_dir: canon_staged,
        ..pending
    })
}

/// Load a persisted pending update and re-verify its signed manifest against `auth`.
pub fn read_pending_state_verified(
    update_dir: &Path,
    auth: &ApplyAuthPolicy<'_>,
) -> Option<PendingUpdate> {
    let pending = read_pending_state(update_dir)?;
    verify_pending_manifest(update_dir, &pending, auth).ok()?;
    Some(pending)
}

pub fn clear_pending_state(update_dir: &Path) {
    let _ = fs::remove_file(update_dir.join(PENDING_FILE_NAME));
    let _ = fs::remove_file(update_dir.join("pending.state.tmp"));
    let _ = fs::remove_file(update_dir.join(PENDING_SUMS_FILE_NAME));
    let _ = fs::remove_file(update_dir.join(PENDING_SIG_FILE_NAME));
    let _ = fs::remove_file(update_dir.join(PENDING_SLHDSA_FILE_NAME));
    let _ = fs::remove_file(update_dir.join(PENDING_ARCHIVE_FILE_NAME));
}

/// Check whether a staged update exists on disk that is strictly newer than `current_version`.
/// Cleans up stale/already-applied staged directories automatically.
pub fn check_pending_update(
    current_exe: &Path,
    current_version: &str,
) -> Option<PendingUpdate> {
    let update_dir = update_dir_for_exe(current_exe).ok()?;
    let pending = read_pending_state(&update_dir)?;
    let cur = Version::parse(current_version)?;
    let staged = Version::parse(&pending.version)?;
    if staged > cur {
        Some(pending)
    } else {
        clear_pending_state(&update_dir);
        let _ = fs::remove_dir_all(&pending.staged_dir);
        None
    }
}

/// Same as [`check_pending_update`], additionally re-verifying persisted manifest signatures
/// against `auth` (fails closed if proof files are missing or tampered).
pub fn check_pending_update_verified(
    current_exe: &Path,
    current_version: &str,
    auth: &ApplyAuthPolicy<'_>,
) -> Option<PendingUpdate> {
    let update_dir = update_dir_for_exe(current_exe).ok()?;
    let pending = check_pending_update(current_exe, current_version)?;
    verify_pending_manifest(&update_dir, &pending, auth).ok()?;
    Some(pending)
}

/// Remove leftover `.old`/`.new` files (recursively) and stray staged zip archives.
pub fn cleanup_old_backups(current_exe: &Path) {
    let Some(exe_dir) = current_exe.parent() else {
        return;
    };
    let update_dir = exe_dir.join(UPDATE_DIR_NAME);
    let mut stack = vec![exe_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path == update_dir {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() && !meta.file_type().is_symlink() && !is_reparse_point(&path) {
                stack.push(path);
            } else if meta.is_file()
                && matches!(path.extension().and_then(|e| e.to_str()), Some("old" | "new"))
            {
                let _ = fs::remove_file(&path);
            }
        }
    }
    if !is_reparse_point(&update_dir)
        && let Ok(entries) = fs::read_dir(&update_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if is_reparse_point(&path) {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("zip"))
                && !name.eq_ignore_ascii_case(PENDING_ARCHIVE_FILE_NAME)
            {
                let _ = fs::remove_file(&path);
            } else if name.starts_with("apply-fresh-") && path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }
}

/// Verify that `dir` is writable by creating and deleting a tiny probe file.
pub fn ensure_dir_writable(dir: &Path) -> Result<(), String> {
    if is_reparse_point(dir) {
        return Err(format!("directory cannot be a reparse point: {}", dir.display()));
    }
    let probe = dir.join(format!(".write-probe-{}.tmp", std::process::id()));
    if is_reparse_point(&probe) {
        return Err(format!("write probe path cannot be a reparse point: {}", probe.display()));
    }
    fs::write(&probe, b"ok").map_err(|e| {
        format!(
            "installation directory is not writable ({}): {e}",
            dir.display()
        )
    })?;
    let _ = fs::remove_file(&probe);
    Ok(())
}

/// Reject symlinks / NTFS reparse points inside an extracted staging directory.
pub fn verify_no_reparse_points(root: &Path) -> Result<(), String> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("failed inspecting staged dir {}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("directory entry error: {e}"))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("metadata error for {}: {e}", path.display()))?;
            if meta.file_type().is_symlink() || is_reparse_point(&path) {
                return Err(format!("staged archive contains unsafe link/reparse point: {}", path.display()));
            }
            if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub(crate) fn is_reparse_point(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileAttributesW(lp_file_name: *const u16) -> u32;
    }

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is NUL-terminated UTF-16.
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn is_reparse_point(_path: &Path) -> bool {
    false
}

/// Extract a validated ZIP archive purely in-process using Rust (`miniz_oxide` DEFLATE +
/// IEEE CRC-32 verification). Spawns zero external subprocesses.
pub fn extract_zip_secure(zip_path: &Path, dest_dir: &Path) -> Result<(), String> {
    if let Err(err) = crate::zip_guard::extract_zip_pure_rust(zip_path, dest_dir) {
        let _ = fs::remove_dir_all(dest_dir);
        return Err(err);
    }
    if let Err(err) = verify_no_reparse_points(dest_dir) {
        let _ = fs::remove_dir_all(dest_dir);
        return Err(err);
    }
    Ok(())
}

/// Apply a verified pending update directly in-process using Windows NTFS rename-in-place
/// (`exe -> exe.old`, `exe.new -> exe`), optionally relaunching the updated executable normally.
/// Spawns zero helper copies, zero detached processes, and zero `OpenProcess`/`WaitForSingleObject`.
pub fn apply_pending_update_in_place(
    current_exe: &Path,
    pending: &PendingUpdate,
    auth: Option<&ApplyAuthPolicy<'_>>,
    relaunch: bool,
) -> Result<(), String> {
    apply_pending_update_in_place_with_hook(current_exe, pending, auth, relaunch, || {})
}

/// Same as [`apply_pending_update_in_place`], invoking `before_relaunch` strictly after the
/// extraction, verification, NTFS swap, and state cleanup complete and immediately before
/// spawning the relaunched process (allows callers to hold a single-instance mutex through the
/// entire swap window).
pub fn apply_pending_update_in_place_with_hook<F>(
    current_exe: &Path,
    pending: &PendingUpdate,
    auth: Option<&ApplyAuthPolicy<'_>>,
    relaunch: bool,
    before_relaunch: F,
) -> Result<(), String>
where
    F: FnOnce(),
{
    let target_dir = current_exe
        .parent()
        .ok_or_else(|| "current executable has no parent directory".to_owned())?;
    ensure_dir_writable(target_dir)?;

    let update_dir = target_dir.join(UPDATE_DIR_NAME);
    let version = &pending.version;
    let exe_name = &pending.exe_name;
    let exe_sha256 = pending.exe_sha256.to_ascii_lowercase();

    let apply_result = (|| -> Result<(PathBuf, PathBuf), String> {
        validate_plain_filename(exe_name)?;
        validate_version_str(version)?;
        if !crate::sha256::hashes_match(&exe_sha256, &exe_sha256) {
            return Err("invalid exe_sha256 digest".to_owned());
        }
        if is_reparse_point(target_dir) {
            return Err("target directory cannot be a reparse point".to_owned());
        }
        if is_reparse_point(&update_dir) {
            return Err("update directory cannot be a reparse point".to_owned());
        }

        let canon_update = fs::canonicalize(&update_dir)
            .map_err(|e| format!("failed resolving update dir: {e}"))?;
        let canon_staged = verify_staged_containment(&update_dir, &pending.staged_dir)?;
        let mut fresh_extract_dir: Option<PathBuf> = None;
        let apply_source_dir = if let Some(policy) = auth {
            let normalized_pending = PendingUpdate {
                version: version.clone(),
                staged_dir: canon_staged.clone(),
                exe_name: exe_name.clone(),
                exe_sha256: exe_sha256.clone(),
                archive_name: pending.archive_name.clone(),
            };
            verify_pending_manifest(&canon_update, &normalized_pending, policy)?;

            // When signatures are enforced, never copy arbitrary pre-extracted sibling files from
            // `staged_dir` (blocks DLL sideloading). Extract the freshly re-hashed `pending.zip`
            // inside the apply boundary and apply strictly from that directory.
            if policy.require_ed25519
                || policy.require_slh_dsa
                || policy.ed25519_pubkey.is_some()
                || policy.slh_dsa_pubkey.is_some()
            {
                let archive_path = canon_update.join(PENDING_ARCHIVE_FILE_NAME);
                let fresh_dir = canon_update.join(format!("apply-fresh-{}", std::process::id()));
                extract_zip_secure(&archive_path, &fresh_dir)?;
                fresh_extract_dir = Some(fresh_dir.clone());
                let Some(root) = crate::resolve_staged_root(&fresh_dir, exe_name) else {
                    let _ = fs::remove_dir_all(&fresh_dir);
                    return Err(format!("verified archive does not contain `{exe_name}`"));
                };
                root
            } else {
                canon_staged.clone()
            }
        } else {
            canon_staged.clone()
        };

        let apply_exe = apply_source_dir.join(exe_name);
        if is_reparse_point(&apply_exe) {
            if let Some(ref fresh_dir) = fresh_extract_dir {
                let _ = fs::remove_dir_all(fresh_dir);
            }
            return Err("staged executable cannot be a reparse point".to_owned());
        }
        let actual_exe_hash = crate::sha256::sha256_file_hex(&apply_exe).map_err(|e| {
            if let Some(ref fresh_dir) = fresh_extract_dir {
                let _ = fs::remove_dir_all(fresh_dir);
            }
            format!("failed hashing staged executable: {e}")
        })?;
        if !crate::sha256::hashes_match(&exe_sha256, &actual_exe_hash) {
            if let Some(ref fresh_dir) = fresh_extract_dir {
                let _ = fs::remove_dir_all(fresh_dir);
            }
            return Err("staged executable SHA-256 mismatch at apply time; aborting".to_owned());
        }

        // Re-verify the installed executable on disk inside the rollback boundary before clearing state.
        let installed_exe = target_dir.join(exe_name);
        let swap_res = apply_staged_directory_checked(&apply_source_dir, target_dir, || {
            if is_reparse_point(&installed_exe) {
                return Err("installed executable cannot be a reparse point".to_owned());
            }
            let installed_hash = crate::sha256::sha256_file_hex(&installed_exe)
                .map_err(|e| format!("failed verifying installed executable: {e}"))?;
            if !crate::sha256::hashes_match(&exe_sha256, &installed_hash) {
                return Err("installed executable SHA-256 mismatch after copy; rolled back".to_owned());
            }
            Ok(())
        });
        if let Some(ref fresh_dir) = fresh_extract_dir {
            let _ = fs::remove_dir_all(fresh_dir);
        }
        swap_res?;
        Ok((canon_update, canon_staged))
    })();

    let (canon_update, canon_staged) = match apply_result {
        Ok(paths) => paths,
        Err(err) => {
            // Quarantine pending state only if `update_dir` and `pending.state` are not reparse points.
            if !is_reparse_point(&update_dir) {
                let pending_file = update_dir.join(PENDING_FILE_NAME);
                let mut failed_file = update_dir.join("pending.state.failed");
                if failed_file.is_file() && !is_reparse_point(&failed_file) {
                    let _ = fs::remove_file(&failed_file);
                } else if failed_file.is_dir() {
                    failed_file = update_dir.join(format!("pending.state.failed.{}", std::process::id()));
                }
                if !is_reparse_point(&pending_file) && !is_reparse_point(&failed_file) {
                    let _ = fs::rename(&pending_file, &failed_file);
                }
            }
            show_update_popup(
                "Notipop-VR Update Failed",
                &format!("Update v{version} could not be applied:\n{err}"),
                8_000,
            );
            return Err(err);
        }
    };

    clear_pending_state(&update_dir);
    let _ = fs::remove_dir_all(&canon_staged);
    // Clean wrapper parent `staged-<ver>` only if empty and strictly inside canonical `update_dir`.
    if let Some(parent) = canon_staged.parent()
        && parent != canon_update
        && parent.starts_with(&canon_update)
    {
        let _ = fs::remove_dir(parent);
    }

    if relaunch {
        let new_exe = target_dir.join(exe_name);
        if !new_exe.is_file() {
            return Err(format!(
                "updated executable missing before relaunch: {}",
                new_exe.display()
            ));
        }
        before_relaunch();
        Command::new(&new_exe)
            .arg("--update-just-applied")
            .arg(version)
            .current_dir(target_dir)
            .spawn()
            .map_err(|e| format!("failed relaunching updated exe: {e}"))?;
    } else {
        before_relaunch();
    }

    Ok(())
}

/// Replace files in `target_dir` from `staged_dir`, preserving user `*.ron` configs and rolling
/// back all renamed `.old` backups if any replacement fails.
pub fn apply_staged_directory(staged_dir: &Path, target_dir: &Path) -> Result<(), String> {
    apply_staged_directory_checked(staged_dir, target_dir, || Ok(()))
}

fn apply_staged_directory_checked<F>(
    staged_dir: &Path,
    target_dir: &Path,
    post_verify: F,
) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String>,
{
    let mut backups: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut created_new: Vec<PathBuf> = Vec::new();

    let result = apply_recursive(staged_dir, target_dir, target_dir, &mut backups, &mut created_new)
        .and_then(|()| post_verify());
    if let Err(err) = result {
        for created in created_new.into_iter().rev() {
            let _ = fs::remove_file(&created);
        }
        for (original, backup) in backups.into_iter().rev() {
            let _ = fs::remove_file(&original);
            let _ = rename_with_retry(&backup, &original);
        }
        return Err(err);
    }
    Ok(())
}

fn should_skip_file(rel_path: &Path) -> bool {
    let Some(name) = rel_path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if lower == UPDATE_DIR_NAME {
        return true;
    }
    // Preserve live user RON configuration files (`notipop-vr.ron`, `vr-notifications.ron`),
    // while still updating shipped `*.ron.example` templates.
    lower.ends_with(".ron")
}

fn is_transient_lock_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        matches!(err.raw_os_error(), Some(5 | 32 | 33))
    }
    #[cfg(not(target_os = "windows"))]
    false
}

fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 0u32;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) if attempt < 8 && is_transient_lock_error(&err) => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(u64::from(attempt) * 50));
            }
            Err(err) => return Err(err),
        }
    }
}

fn files_identical(a: &Path, b: &Path) -> bool {
    use std::io::Read as _;
    let (Ok(ma), Ok(mb)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) else {
        return false;
    };
    if !ma.is_file()
        || !mb.is_file()
        || ma.file_type().is_symlink()
        || mb.file_type().is_symlink()
        || is_reparse_point(a)
        || is_reparse_point(b)
        || ma.len() != mb.len()
    {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (fs::File::open(a), fs::File::open(b)) else {
        return false;
    };
    let mut buf_a = [0u8; 16 * 1024];
    let mut buf_b = [0u8; 16 * 1024];
    loop {
        let Ok(na) = fa.read(&mut buf_a) else {
            return false;
        };
        if na == 0 {
            let mut extra = [0u8; 1];
            return matches!(fb.read(&mut extra), Ok(0));
        }
        if fb.read_exact(&mut buf_b[..na]).is_err() || buf_a[..na] != buf_b[..na] {
            return false;
        }
    }
}

fn choose_backup_path(dst_path: &Path) -> Result<PathBuf, String> {
    let mut backup = dst_path.as_os_str().to_owned();
    backup.push(".old");
    let primary = PathBuf::from(backup);
    if is_reparse_point(&primary) {
        return Err(format!(
            "backup path cannot be a reparse point: {}",
            primary.display()
        ));
    }
    if primary.is_dir() {
        return Err(format!(
            "backup path is a directory: {}",
            primary.display()
        ));
    }
    if !primary.exists() || fs::remove_file(&primary).is_ok() {
        return Ok(primary);
    }
    // Primary `.old` is still locked (e.g., older process or AV scan): pick a unique `.old`
    // name so the swap still succeeds; `cleanup_old_backups` removes all `*.old` next startup.
    let pid = std::process::id();
    for seq in 0u32..32 {
        let mut alt_os = dst_path.as_os_str().to_owned();
        alt_os.push(format!(".{pid}.{seq}.old"));
        let alt = PathBuf::from(alt_os);
        if is_reparse_point(&alt) {
            continue;
        }
        if !alt.exists() {
            return Ok(alt);
        }
    }
    Err(format!(
        "no available backup path for {}",
        dst_path.display()
    ))
}

fn apply_recursive(
    src_dir: &Path,
    dst_dir: &Path,
    root_dst: &Path,
    backups: &mut Vec<(PathBuf, PathBuf)>,
    created_new: &mut Vec<PathBuf>,
) -> Result<(), String> {
    fs::create_dir_all(dst_dir)
        .map_err(|e| format!("failed creating target dir {}: {e}", dst_dir.display()))?;
    if is_reparse_point(dst_dir) {
        return Err(format!("target subdirectory cannot be a reparse point: {}", dst_dir.display()));
    }
    for entry in fs::read_dir(src_dir).map_err(|e| format!("read_dir failed: {e}"))? {
        let entry = entry.map_err(|e| format!("dir entry failed: {e}"))?;
        let src_path = entry.path();
        let file_name = entry.file_name();
        let dst_path = dst_dir.join(&file_name);
        let rel = dst_path.strip_prefix(root_dst).unwrap_or(&dst_path);
        if should_skip_file(rel) {
            continue;
        }
        let meta = fs::symlink_metadata(&src_path).map_err(|e| format!("metadata failed: {e}"))?;
        if meta.file_type().is_symlink() || is_reparse_point(&src_path) {
            return Err(format!("refusing reparse point in staged dir: {}", src_path.display()));
        }
        if meta.is_dir() {
            if dst_path.is_file() {
                return Err(format!("cannot replace file with directory: {}", dst_path.display()));
            }
            apply_recursive(&src_path, &dst_path, root_dst, backups, created_new)?;
        } else if meta.is_file() {
            if is_reparse_point(&dst_path) {
                return Err(format!("refusing to replace reparse point: {}", dst_path.display()));
            }
            if dst_path.is_dir() {
                return Err(format!("cannot replace directory with file: {}", dst_path.display()));
            }
            // Skip replacing existing regular files whose bytes are already identical (reduces
            // lock contention on unchanged DLLs and avoids unnecessary disk churn).
            if dst_path.exists() && files_identical(&src_path, &dst_path) {
                continue;
            }
            // Write to sibling `.new` and sync before touching the live destination file.
            let mut new_os = dst_path.as_os_str().to_owned();
            new_os.push(".new");
            let new_path = PathBuf::from(new_os);
            if is_reparse_point(&new_path) {
                return Err(format!("temp path cannot be a reparse point: {}", new_path.display()));
            }
            if new_path.exists() {
                let _ = fs::remove_file(&new_path);
            }
            {
                let mut src_f = fs::File::open(&src_path)
                    .map_err(|e| format!("failed opening staged {}: {e}", src_path.display()))?;
                let mut dst_f = fs::File::create(&new_path)
                    .map_err(|e| format!("failed creating temp {}: {e}", new_path.display()))?;
                std::io::copy(&mut src_f, &mut dst_f)
                    .map_err(|e| format!("failed copying {}: {e}", src_path.display()))?;
                dst_f
                    .sync_all()
                    .map_err(|e| format!("failed syncing {}: {e}", new_path.display()))?;
            }
            if dst_path.exists() {
                let backup_path = match choose_backup_path(&dst_path) {
                    Ok(p) => p,
                    Err(err) => {
                        let _ = fs::remove_file(&new_path);
                        return Err(err);
                    }
                };
                rename_with_retry(&dst_path, &backup_path).map_err(|e| {
                    let _ = fs::remove_file(&new_path);
                    format!(
                        "failed backing up {} -> {}: {e}",
                        dst_path.display(),
                        backup_path.display()
                    )
                })?;
                backups.push((dst_path.clone(), backup_path));
            } else {
                created_new.push(dst_path.clone());
            }
            rename_with_retry(&new_path, &dst_path).map_err(|e| {
                let _ = fs::remove_file(&new_path);
                format!(
                    "failed committing {} -> {}: {e}",
                    new_path.display(),
                    dst_path.display()
                )
            })?;
        }
    }
    Ok(())
}

/// Display a native topmost Windows popup informing the user about the pending self-update.
/// Uses `MessageBoxTimeoutW` (auto-dismissing after `timeout_ms` so headless/VR-headset users
/// are never blocked waiting to click OK) and falls back cleanly to `MessageBoxW`.
#[cfg(target_os = "windows")]
pub fn show_update_popup(title: &str, message: &str, timeout_ms: u32) {
    use std::ffi::{c_char, c_void};
    const MB_OK: u32 = 0x0000_0000;
    const MB_ICONINFORMATION: u32 = 0x0000_0040;
    const MB_TOPMOST: u32 = 0x0004_0000;
    const MB_SETFOREGROUND: u32 = 0x0001_0000;

    type MessageBoxTimeoutWFn =
        unsafe extern "system" fn(*mut c_void, *const u16, *const u16, u32, u16, u32) -> i32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(
            hwnd: *mut c_void,
            lp_text: *const u16,
            lp_caption: *const u16,
            u_type: u32,
        ) -> i32;
    }

    let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let msg_w: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let flags = MB_OK | MB_ICONINFORMATION | MB_TOPMOST | MB_SETFOREGROUND;
    let user32_w: Vec<u16> = "user32.dll\0".encode_utf16().collect();

    // SAFETY: `user32.dll` is already mapped via the static `MessageBoxW` import, so
    // `GetModuleHandleW` resolves it safely without modifying the DLL refcount.
    unsafe {
        let lib = GetModuleHandleW(user32_w.as_ptr());
        if !lib.is_null() {
            let sym = GetProcAddress(lib, c"MessageBoxTimeoutW".as_ptr());
            if !sym.is_null() {
                let func: MessageBoxTimeoutWFn = std::mem::transmute(sym);
                let _ = func(
                    std::ptr::null_mut(),
                    msg_w.as_ptr(),
                    title_w.as_ptr(),
                    flags,
                    0,
                    timeout_ms,
                );
                return;
            }
        }
        let _ = MessageBoxW(std::ptr::null_mut(), msg_w.as_ptr(), title_w.as_ptr(), flags);
    }
}

#[cfg(not(target_os = "windows"))]
pub fn show_update_popup(_title: &str, _message: &str, _timeout_ms: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_staged_directory_replaces_exe_and_preserves_user_ron() {
        let base = std::env::temp_dir().join(format!("gh-upd-apply-{}", std::process::id()));
        let staged = base.join("staged");
        let target = base.join("target");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(staged.join("docs")).unwrap();
        fs::create_dir_all(&target).unwrap();

        fs::write(target.join("notipop-vr.exe"), b"OLD").unwrap();
        fs::write(target.join("notipop-vr.ron"), b"user-config").unwrap();
        fs::write(staged.join("notipop-vr.exe"), b"NEW").unwrap();
        fs::write(staged.join("notipop-vr.ron"), b"shipped-should-skip").unwrap();
        fs::write(staged.join("notipop-vr.ron.example"), b"example-new").unwrap();
        fs::write(staged.join("docs/guide.md"), b"new-docs").unwrap();

        apply_staged_directory(&staged, &target).expect("apply succeeded");

        assert_eq!(fs::read(target.join("notipop-vr.exe")).unwrap(), b"NEW");
        assert_eq!(fs::read(target.join("notipop-vr.exe.old")).unwrap(), b"OLD");
        assert_eq!(fs::read(target.join("notipop-vr.ron")).unwrap(), b"user-config");
        assert_eq!(fs::read(target.join("notipop-vr.ron.example")).unwrap(), b"example-new");
        assert_eq!(fs::read(target.join("docs/guide.md")).unwrap(), b"new-docs");

        cleanup_old_backups(&target.join("notipop-vr.exe"));
        assert!(!target.join("notipop-vr.exe.old").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn pending_state_round_trips_and_cleans_stale_versions() {
        let base = std::env::temp_dir().join(format!("gh-upd-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let exe = base.join("notipop-vr.exe");
        let update_dir = base.join(UPDATE_DIR_NAME);
        let staged_dir = update_dir.join("staged-0.4.0");
        fs::create_dir_all(&staged_dir).unwrap();
        fs::write(&exe, b"cur").unwrap();
        fs::write(staged_dir.join("notipop-vr.exe"), b"new").unwrap();

        let exe_hash = crate::sha256::sha256_hex(b"new");
        let canon_staged = fs::canonicalize(&staged_dir).unwrap();
        let pending = PendingUpdate {
            version: "0.4.0".to_owned(),
            staged_dir: canon_staged.clone(),
            exe_name: "notipop-vr.exe".to_owned(),
            exe_sha256: exe_hash,
            archive_name: Some("notipop-vr-v0.4.0-win64.zip".to_owned()),
        };
        write_pending_state(&update_dir, &pending).unwrap();

        assert_eq!(check_pending_update(&exe, "0.3.0"), Some(pending.clone()));

        // Missing proof files must fail closed when apply-time auth requires signatures.
        let dummy_pk = [0x11u8; 32];
        let strict_auth = ApplyAuthPolicy {
            ed25519_pubkey: Some(&dummy_pk),
            slh_dsa_pubkey: Some(&dummy_pk),
            require_ed25519: true,
            require_slh_dsa: true,
            require_exe_checksum: true,
            expected_exe_name: Some("notipop-vr.exe"),
            asset_prefix: Some("notipop-vr-v"),
            asset_suffix: Some("-win64.zip"),
            current_version: Some("0.3.0"),
        };
        assert_eq!(check_pending_update_verified(&exe, "0.3.0", &strict_auth), None);

        // Path traversal exe_name must be rejected.
        assert!(validate_plain_filename("../evil.exe").is_err());
        assert!(validate_plain_filename("sub/app.exe").is_err());
        assert!(validate_plain_filename("app.exe").is_ok());

        // Tampering with staged exe must fail closed and reject the pending update.
        fs::write(canon_staged.join("notipop-vr.exe"), b"TAMPERED").unwrap();
        assert_eq!(check_pending_update(&exe, "0.3.0"), None);

        // Restore and verify stale version cleanup.
        fs::write(canon_staged.join("notipop-vr.exe"), b"new").unwrap();
        assert_eq!(check_pending_update(&exe, "0.4.0"), None);
        assert!(!canon_staged.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn verify_pending_manifest_checks_ed25519_and_binds_archive_and_exe_hash() {
        // RFC 8032 §7.1 TEST 1 keypair signing a SHA256SUMS.txt manifest.
        let ed_pk: [u8; 32] = [
            0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64,
            0x07, 0x3a, 0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68,
            0xf7, 0x07, 0x51, 0x1a,
        ];
        let base = std::env::temp_dir().join(format!("gh-upd-proof-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let update_dir = base.join(UPDATE_DIR_NAME);
        let staged = update_dir.join("staged-0.4.0");
        fs::create_dir_all(&staged).unwrap();
        let exe_hash = crate::sha256::sha256_hex(b"new");
        let empty_msg = b"";
        let sig_empty: [u8; 64] = [
            0xe5, 0x56, 0x43, 0x00, 0xc3, 0x60, 0xac, 0x72, 0x90, 0x86, 0xe2, 0xcc, 0x80, 0x6e,
            0x82, 0x8a, 0x84, 0x87, 0x7f, 0x1e, 0xb8, 0xe5, 0xd9, 0x74, 0xd8, 0x73, 0xe0, 0x65,
            0x22, 0x49, 0x01, 0x55, 0x5f, 0xb8, 0x82, 0x15, 0x90, 0xa3, 0x3b, 0xac, 0xc6, 0x1e,
            0x39, 0x70, 0x1c, 0xf9, 0xb4, 0x6b, 0xd2, 0x5b, 0xf5, 0xf0, 0x59, 0x5b, 0xbe, 0x24,
            0x65, 0x51, 0x41, 0x43, 0x8e, 0x7a, 0x10, 0x0b,
        ];
        let pending = PendingUpdate {
            version: "0.4.0".to_owned(),
            staged_dir: staged,
            exe_name: "notipop-vr.exe".to_owned(),
            exe_sha256: exe_hash.clone(),
            archive_name: Some("notipop-vr-v0.4.0-win64.zip".to_owned()),
        };
        let auth_no_pq = ApplyAuthPolicy {
            ed25519_pubkey: Some(&ed_pk),
            slh_dsa_pubkey: None,
            require_ed25519: true,
            require_slh_dsa: false,
            require_exe_checksum: true,
            expected_exe_name: Some("notipop-vr.exe"),
            asset_prefix: Some("notipop-vr-v"),
            asset_suffix: Some("-win64.zip"),
            current_version: Some("0.3.0"),
        };

        // Signed empty manifest fails because archive/exe entries are missing.
        write_pending_proof_files(&update_dir, Some(empty_msg), Some(&sig_empty), None).unwrap();
        assert!(verify_pending_manifest(&update_dir, &pending, &auth_no_pq).is_err());

        // Unsigned non-empty manifest fails Ed25519 verification even with matching exe hash.
        let forged_sums = format!(
            "{}  notipop-vr-v0.4.0-win64.zip\n{exe_hash}  notipop-vr-v0.4.0-win64/notipop-vr.exe\n",
            "a".repeat(64)
        );
        write_pending_proof_files(
            &update_dir,
            Some(forged_sums.as_bytes()),
            Some(&sig_empty),
            None,
        )
        .unwrap();
        assert!(verify_pending_manifest(&update_dir, &pending, &auth_no_pq).is_err());

        // With no sig requirement, matching manifest passes and mismatched archive name fails.
        let auth_hash_only = ApplyAuthPolicy {
            ed25519_pubkey: None,
            slh_dsa_pubkey: None,
            require_ed25519: false,
            require_slh_dsa: false,
            require_exe_checksum: true,
            expected_exe_name: Some("notipop-vr.exe"),
            asset_prefix: Some("notipop-vr-v"),
            asset_suffix: Some("-win64.zip"),
            current_version: Some("0.3.0"),
        };
        assert!(verify_pending_manifest(&update_dir, &pending, &auth_hash_only).is_ok());
        // Reject exe_name == archive_name and unpinned exe_name substitutions.
        let mut zip_as_exe = pending.clone();
        zip_as_exe.exe_name = "notipop-vr-v0.4.0-win64.zip".to_owned();
        assert!(verify_pending_manifest(&update_dir, &zip_as_exe, &auth_hash_only).is_err());
        let auth_unpinned_exe = ApplyAuthPolicy {
            expected_exe_name: None,
            ..auth_hash_only
        };
        assert!(verify_pending_manifest(&update_dir, &zip_as_exe, &auth_unpinned_exe).is_err());
        // Reject downgrade/same-version replay.
        let mut downgrade = pending.clone();
        downgrade.version = "0.3.0".to_owned();
        downgrade.archive_name = Some("notipop-vr-v0.3.0-win64.zip".to_owned());
        assert!(verify_pending_manifest(&update_dir, &downgrade, &auth_hash_only).is_err());
        let mut wrong_ver = pending.clone();
        wrong_ver.version = "0.4.1".to_owned();
        assert!(verify_pending_manifest(&update_dir, &wrong_ver, &auth_hash_only).is_err());
        // Oversized pending.state must be rejected by bounded read.
        fs::write(
            update_dir.join(PENDING_FILE_NAME),
            vec![b'x'; MAX_PENDING_STATE_BYTES + 1],
        )
        .unwrap();
        assert_eq!(read_pending_state(&update_dir), None);

        // Require PQ fails closed when SLH-DSA key is unset.
        let auth_req_pq = ApplyAuthPolicy {
            require_slh_dsa: true,
            ..auth_hash_only
        };
        assert!(verify_pending_manifest(&update_dir, &pending, &auth_req_pq).is_err());

        clear_pending_state(&update_dir);
        assert!(!update_dir.join(PENDING_SUMS_FILE_NAME).exists());
        assert!(!update_dir.join(PENDING_SIG_FILE_NAME).exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn apply_pending_update_in_place_swaps_and_preserves_ron() {
        let base = std::env::temp_dir().join(format!("gh-upd-inplace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let update_dir = base.join(UPDATE_DIR_NAME);
        let wrapper = update_dir.join("staged-0.4.2");
        let staged = wrapper.join("notipop-vr-v0.4.2-win64");
        fs::create_dir_all(&staged).unwrap();

        let current_exe = base.join("notipop-vr.exe");
        fs::write(&current_exe, b"OLD-BIN").unwrap();
        fs::write(base.join("notipop-vr.ron"), b"user-config").unwrap();
        fs::write(staged.join("notipop-vr.exe"), b"NEW-BIN").unwrap();

        let exe_hash = crate::sha256::sha256_hex(b"NEW-BIN");
        let pending = PendingUpdate {
            version: "0.4.2".to_owned(),
            staged_dir: staged.clone(),
            exe_name: "notipop-vr.exe".to_owned(),
            exe_sha256: exe_hash,
            archive_name: Some("notipop-vr-v0.4.2-win64.zip".to_owned()),
        };
        write_pending_state(&update_dir, &pending).unwrap();

        apply_pending_update_in_place(&current_exe, &pending, None, false)
            .expect("in-place swap succeeds");

        assert_eq!(fs::read(&current_exe).unwrap(), b"NEW-BIN");
        assert_eq!(fs::read(base.join("notipop-vr.exe.old")).unwrap(), b"OLD-BIN");
        assert_eq!(fs::read(base.join("notipop-vr.ron")).unwrap(), b"user-config");
        assert!(!update_dir.join(PENDING_FILE_NAME).exists());
        assert!(!staged.exists());
        assert!(!wrapper.exists());

        cleanup_old_backups(&current_exe);
        assert!(!base.join("notipop-vr.exe.old").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn apply_skips_identical_files_and_cleans_stale_apply_fresh_dirs() {
        let base = std::env::temp_dir().join(format!("gh-upd-ident-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let staged = base.join("staged");
        let target = base.join("target");
        let update_dir = target.join(UPDATE_DIR_NAME);
        let stale_fresh = update_dir.join("apply-fresh-99999");
        fs::create_dir_all(&staged).unwrap();
        fs::create_dir_all(&stale_fresh).unwrap();

        fs::write(target.join("same.dll"), b"UNCHANGED-BYTES").unwrap();
        fs::write(staged.join("same.dll"), b"UNCHANGED-BYTES").unwrap();
        fs::write(target.join("app.exe"), b"V1").unwrap();
        fs::write(staged.join("app.exe"), b"V2").unwrap();
        fs::write(stale_fresh.join("leftover.bin"), b"stale").unwrap();

        apply_staged_directory(&staged, &target).expect("apply succeeds");
        assert!(!target.join("same.dll.old").exists(), "identical file should not churn");
        assert_eq!(fs::read(target.join("app.exe")).unwrap(), b"V2");
        assert_eq!(fs::read(target.join("app.exe.old")).unwrap(), b"V1");

        cleanup_old_backups(&target.join("app.exe"));
        assert!(!target.join("app.exe.old").exists());
        assert!(!stale_fresh.exists(), "stale apply-fresh dir should be cleaned");

        // Verify unique backup fallback works when primary `.old` cannot be removed (locked).
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let primary_old = target.join("app.exe.old");
            fs::write(&primary_old, b"LOCKED-OLD").unwrap();
            let _lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&primary_old)
                .expect("lock primary .old");
            let alt = choose_backup_path(&target.join("app.exe")).expect("fallback backup path");
            assert_ne!(alt, primary_old);
            assert_eq!(alt.extension().and_then(|e| e.to_str()), Some("old"));
            drop(_lock);
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn apply_staged_directory_checked_rolls_back_on_post_verify_error() {
        let base = std::env::temp_dir().join(format!("gh-upd-rollback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let staged = base.join("staged");
        let target = base.join("target");
        fs::create_dir_all(&staged).unwrap();
        fs::create_dir_all(&target).unwrap();

        fs::write(target.join("notipop-vr.exe"), b"GOOD-OLD").unwrap();
        fs::write(staged.join("notipop-vr.exe"), b"BAD-NEW").unwrap();
        fs::write(staged.join("added.dll"), b"NEW-SIBLING").unwrap();

        let res = apply_staged_directory_checked(&staged, &target, || {
            Err("simulated hash mismatch".to_owned())
        });
        assert!(res.is_err());
        assert_eq!(fs::read(target.join("notipop-vr.exe")).unwrap(), b"GOOD-OLD");
        assert!(!target.join("added.dll").exists());
        assert!(!target.join("notipop-vr.exe.old").exists());

        let _ = fs::remove_dir_all(&base);
    }
}
