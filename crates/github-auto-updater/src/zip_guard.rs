//! Pure-Rust ZIP validator and extractor (blocks zip-slip, symlinks, encryption,
//! CRC mismatches, and zip bombs — zero external subprocesses).

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const EOCD_SIG: u32 = 0x0605_4b50;
const CD_SIG: u32 = 0x0201_4b50;
const MAX_ENTRIES: usize = 256;
const MAX_TOTAL_UNCOMPRESSED: u64 = 256 * 1024 * 1024;
const MAX_ENTRY_UNCOMPRESSED: u64 = 128 * 1024 * 1024;
const MAX_ENTRY_COMPRESSED: u64 = MAX_ENTRY_UNCOMPRESSED + 64 * 1024;
const MAX_ARCHIVE_FILE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_EOCD_SEARCH: u64 = 65_557; // 65535 comment + 22 header

/// Validate every entry in a ZIP archive against traversal, symlinks, encryption, and bomb limits.
pub fn validate_zip_archive(path: &Path) -> Result<Vec<String>, String> {
    let mut file = open_regular_zip(path)?;
    let entries = parse_and_validate_entries(&mut file)?;
    Ok(entries.into_iter().map(|e| e.normalized).collect())
}

fn open_regular_zip(path: &Path) -> Result<File, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("failed to stat archive: {e}"))?;
    if !meta.is_file() || meta.file_type().is_symlink() || crate::apply::is_reparse_point(path) {
        return Err("archive path must be a regular non-reparse file".to_owned());
    }
    File::open(path).map_err(|e| format!("failed to open archive: {e}"))
}

struct ValidatedZipEntry {
    normalized: String,
    is_dir: bool,
    method: u16,
    crc32: u32,
    comp_size: u64,
    uncomp_size: u64,
    lfh_data_offset: u64,
}

fn parse_and_validate_entries(file: &mut File) -> Result<Vec<ValidatedZipEntry>, String> {
    let file_len = file
        .metadata()
        .map_err(|e| format!("failed to stat archive: {e}"))?
        .len();
    if file_len < 22 {
        return Err("archive is too small to be a valid ZIP".to_owned());
    }
    if file_len > MAX_ARCHIVE_FILE_BYTES {
        return Err("archive exceeds maximum allowed file size".to_owned());
    }

    let tail_len = file_len.min(MAX_EOCD_SEARCH) as usize;
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))
        .map_err(|e| format!("seek failed: {e}"))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)
        .map_err(|e| format!("read EOCD tail failed: {e}"))?;

    let mut eocd_off = None;
    for i in (0..=tail.len() - 22).rev() {
        if read_u32_le(&tail[i..]) == EOCD_SIG {
            let comment_len = read_u16_le(&tail[i + 20..]) as usize;
            if i + 22 + comment_len == tail.len() {
                eocd_off = Some(i);
                break;
            }
        }
    }
    let eocd = eocd_off.ok_or_else(|| "ZIP End-of-Central-Directory record not found".to_owned())?;
    let eocd_abs_offset = tail_start.saturating_add(eocd as u64);
    let disk_no = read_u16_le(&tail[eocd + 4..]);
    let cd_disk = read_u16_le(&tail[eocd + 6..]);
    let disk_entries = read_u16_le(&tail[eocd + 8..]) as usize;
    let total_entries = read_u16_le(&tail[eocd + 10..]) as usize;
    let cd_size = read_u32_le(&tail[eocd + 12..]) as u64;
    let cd_offset = read_u32_le(&tail[eocd + 16..]) as u64;

    if disk_no != 0 || cd_disk != 0 || disk_entries != total_entries {
        return Err("multi-disk ZIP archives are not supported".to_owned());
    }
    if total_entries == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        return Err("ZIP64 archives are not supported".to_owned());
    }
    if total_entries > MAX_ENTRIES {
        return Err(format!("ZIP contains too many entries ({total_entries} > {MAX_ENTRIES})"));
    }
    if cd_offset.saturating_add(cd_size) > eocd_abs_offset || cd_size > 16 * 1024 * 1024 {
        return Err("ZIP Central Directory bounds are invalid".to_owned());
    }

    file.seek(SeekFrom::Start(cd_offset))
        .map_err(|e| format!("seek to Central Directory failed: {e}"))?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd)
        .map_err(|e| format!("read Central Directory failed: {e}"))?;

    let mut pos = 0usize;
    let mut total_uncompressed = 0u64;
    let mut seen = HashSet::with_capacity(total_entries);
    let mut entries = Vec::with_capacity(total_entries);

    for _ in 0..total_entries {
        if pos + 46 > cd.len() || read_u32_le(&cd[pos..]) != CD_SIG {
            return Err("corrupt ZIP Central Directory entry".to_owned());
        }
        let version_made_by = read_u16_le(&cd[pos + 4..]);
        let flags = read_u16_le(&cd[pos + 8..]);
        let method = read_u16_le(&cd[pos + 10..]);
        let crc32 = read_u32_le(&cd[pos + 16..]);
        let comp_size = read_u32_le(&cd[pos + 20..]) as u64;
        let uncomp_size = read_u32_le(&cd[pos + 24..]) as u64;
        let name_len = read_u16_le(&cd[pos + 28..]) as usize;
        let extra_len = read_u16_le(&cd[pos + 30..]) as usize;
        let comment_len = read_u16_le(&cd[pos + 32..]) as usize;
        let ext_attrs = read_u32_le(&cd[pos + 38..]);
        let lfh_offset = read_u32_le(&cd[pos + 42..]) as u64;

        let entry_end = pos + 46 + name_len + extra_len + comment_len;
        if entry_end > cd.len() {
            return Err("truncated ZIP Central Directory entry metadata".to_owned());
        }
        // Reject traditional (bit 0), strong (bit 6), and masked-CD (bit 13) encryption.
        if flags & 0x2041 != 0 {
            return Err("encrypted ZIP entries are not allowed".to_owned());
        }
        if !matches!(method, 0 | 8) {
            return Err(format!("unsupported ZIP compression method ({method})"));
        }
        if method == 0 && comp_size != uncomp_size {
            return Err("stored ZIP entry compressed/uncompressed size mismatch".to_owned());
        }
        if comp_size > MAX_ENTRY_COMPRESSED {
            return Err("ZIP entry exceeds maximum compressed size".to_owned());
        }
        if uncomp_size > MAX_ENTRY_UNCOMPRESSED {
            return Err("ZIP entry exceeds maximum uncompressed size".to_owned());
        }
        if comp_size >= 1024 && uncomp_size > comp_size.saturating_mul(100) {
            return Err("ZIP entry compression ratio exceeds safety limit".to_owned());
        }
        total_uncompressed = total_uncompressed.saturating_add(uncomp_size);
        if total_uncompressed > MAX_TOTAL_UNCOMPRESSED {
            return Err("ZIP archive total uncompressed size exceeds safety limit".to_owned());
        }

        // Reject Unix/macOS symlinks and special device/FIFO entries; reject NTFS reparse attrs.
        let creator_os = version_made_by >> 8;
        if matches!(creator_os, 3 | 19) {
            let mode_type = (ext_attrs >> 16) & 0o170000;
            if mode_type == 0o120000
                || (mode_type != 0 && mode_type != 0o100000 && mode_type != 0o040000)
            {
                return Err("ZIP archive contains unsafe symlink or special file".to_owned());
            }
        }
        if matches!(creator_os, 0 | 10 | 14) && (ext_attrs & 0x0400) != 0 {
            return Err("ZIP archive contains an NTFS reparse point attribute".to_owned());
        }

        let name_bytes = &cd[pos + 46..pos + 46 + name_len];
        let raw_name =
            std::str::from_utf8(name_bytes).map_err(|_| "ZIP entry name is not valid UTF-8")?;
        let normalized = validate_entry_path(raw_name)?;

        // Cross-check Local File Header signature and name to prevent CD/LFH parser differentials.
        if lfh_offset.saturating_add(30 + name_len as u64) > cd_offset {
            return Err("ZIP Local File Header offset out of bounds".to_owned());
        }
        file.seek(SeekFrom::Start(lfh_offset))
            .map_err(|e| format!("seek to Local File Header failed: {e}"))?;
        let mut lfh = [0u8; 30];
        file.read_exact(&mut lfh)
            .map_err(|e| format!("read Local File Header failed: {e}"))?;
        if read_u32_le(&lfh) != 0x0403_4b50 {
            return Err("invalid ZIP Local File Header signature".to_owned());
        }
        let lfh_flags = read_u16_le(&lfh[6..]);
        let lfh_method = read_u16_le(&lfh[8..]);
        let lfh_crc = read_u32_le(&lfh[14..]);
        let lfh_comp = read_u32_le(&lfh[18..]) as u64;
        let lfh_uncomp = read_u32_le(&lfh[22..]) as u64;
        if lfh_flags != flags || lfh_method != method {
            return Err("ZIP Local File Header flags/method mismatch".to_owned());
        }
        if (flags & 0x0008) == 0
            && (lfh_comp != comp_size || lfh_uncomp != uncomp_size || lfh_crc != crc32)
        {
            return Err("ZIP Local File Header CRC/size mismatch".to_owned());
        }
        let lfh_name_len = read_u16_le(&lfh[26..]) as usize;
        let lfh_extra_len = read_u16_le(&lfh[28..]) as usize;
        if lfh_name_len != name_len {
            return Err("ZIP Local File Header name length mismatch".to_owned());
        }
        let lfh_data_offset = lfh_offset
            .saturating_add(30)
            .saturating_add(lfh_name_len as u64)
            .saturating_add(lfh_extra_len as u64);
        if lfh_data_offset.saturating_add(comp_size) > cd_offset {
            return Err("ZIP entry data extends past Central Directory".to_owned());
        }
        let mut lfh_name = vec![0u8; lfh_name_len];
        file.read_exact(&mut lfh_name)
            .map_err(|e| format!("read Local File Header name failed: {e}"))?;
        if lfh_name != name_bytes {
            return Err("ZIP Local File Header filename mismatch".to_owned());
        }
        let fold_key = normalized.to_lowercase();
        if !seen.insert(fold_key) {
            return Err(format!("duplicate ZIP entry path `{normalized}`"));
        }
        let is_dir = raw_name.ends_with('/') || raw_name.ends_with('\\');
        entries.push(ValidatedZipEntry {
            normalized,
            is_dir,
            method,
            crc32,
            comp_size,
            uncomp_size,
            lfh_data_offset,
        });
        pos = entry_end;
    }
    if pos != cd.len() {
        return Err("trailing bytes in ZIP Central Directory".to_owned());
    }

    Ok(entries)
}

/// Extract a validated ZIP archive purely in-process using Rust (`miniz_oxide` DEFLATE +
/// pure-Rust IEEE CRC-32 verification). Spawns zero external processes and cleans `dest_dir`
/// on any extraction error.
pub fn extract_zip_pure_rust(zip_path: &Path, dest_dir: &Path) -> Result<(), String> {
    use std::io::Write as _;

    // Open once without following symlinks/reparse points so validation and extraction read
    // the exact same file object (closes TOCTOU reopen window).
    let mut file = open_regular_zip(zip_path)?;
    let entries = parse_and_validate_entries(&mut file)?;
    if crate::apply::is_reparse_point(dest_dir) {
        return Err(format!("staging directory cannot be a reparse point: {}", dest_dir.display()));
    }
    if dest_dir.exists() {
        std::fs::remove_dir_all(dest_dir)
            .map_err(|e| format!("failed clearing staging dir: {e}"))?;
    }
    std::fs::create_dir_all(dest_dir)
        .map_err(|e| format!("failed creating staging dir: {e}"))?;

    let res = (|| -> Result<(), String> {
        for entry in entries {
            let mut out_path = dest_dir.to_path_buf();
            for seg in entry.normalized.split('/') {
                out_path.push(seg);
            }
            if entry.is_dir {
                std::fs::create_dir_all(&out_path)
                    .map_err(|e| format!("failed creating directory {}: {e}", out_path.display()))?;
                if crate::apply::is_reparse_point(&out_path) {
                    return Err(format!("extracted directory cannot be a reparse point: {}", out_path.display()));
                }
                continue;
            }
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed creating parent dir {}: {e}", parent.display()))?;
                if crate::apply::is_reparse_point(parent) {
                    return Err(format!("extracted parent dir cannot be a reparse point: {}", parent.display()));
                }
            }
            if crate::apply::is_reparse_point(&out_path) {
                return Err(format!("extracted file target cannot be a reparse point: {}", out_path.display()));
            }

            file.seek(SeekFrom::Start(entry.lfh_data_offset))
                .map_err(|e| format!("seek failed for `{}`: {e}", entry.normalized))?;
            let mut comp_buf = vec![0u8; entry.comp_size as usize];
            file.read_exact(&mut comp_buf)
                .map_err(|e| format!("read failed for `{}`: {e}", entry.normalized))?;

            let plain = match entry.method {
                0 => {
                    if comp_buf.len() as u64 != entry.uncomp_size {
                        return Err(format!("stored entry size mismatch for `{}`", entry.normalized));
                    }
                    comp_buf
                }
                8 => {
                    let limit = entry.uncomp_size as usize;
                    let data = miniz_oxide::inflate::decompress_to_vec_with_limit(&comp_buf, limit)
                        .map_err(|e| format!("DEFLATE decompression failed for `{}`: {e}", entry.normalized))?;
                    drop(comp_buf);
                    if data.len() as u64 != entry.uncomp_size {
                        return Err(format!("DEFLATE output size mismatch for `{}`", entry.normalized));
                    }
                    data
                }
                other => return Err(format!("unsupported ZIP compression method ({other})")),
            };

            let actual_crc = crc32_ieee(&plain);
            if actual_crc != entry.crc32 {
                return Err(format!("CRC-32 mismatch for `{}`", entry.normalized));
            }

            let mut out_f = File::create(&out_path)
                .map_err(|e| format!("failed creating extracted file `{}`: {e}", entry.normalized))?;
            out_f
                .write_all(&plain)
                .map_err(|e| format!("failed writing extracted file `{}`: {e}", entry.normalized))?;
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_dir_all(dest_dir);
    }
    res
}

/// Pure-Rust IEEE 802.3 CRC-32 (polynomial `0xEDB8_8320`).
fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
        }
    }
    !crc
}

fn validate_entry_path(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("ZIP contains an empty entry name".to_owned());
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(format!("ZIP contains an absolute path `{raw}`"));
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("ZIP entry name contains control characters".to_owned());
    }
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(format!("invalid ZIP directory path `{raw}`"));
    }
    for (idx, seg) in trimmed.split('/').enumerate() {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!("ZIP contains unsafe path segment in `{raw}`"));
        }
        if idx == 0 && seg.contains(':') {
            return Err(format!("ZIP contains drive-qualified path `{raw}`"));
        }
        if seg
            .bytes()
            .any(|b| matches!(b, b'<' | b'>' | b':' | b'"' | b'|' | b'?' | b'*'))
        {
            return Err(format!("ZIP contains illegal filename character in `{raw}`"));
        }
        if seg.ends_with('.') || seg.ends_with(' ') {
            return Err(format!("ZIP contains trailing dot/space segment in `{raw}`"));
        }
        let stem = seg.split('.').next().unwrap_or(seg).to_ascii_uppercase();
        if matches!(
            stem.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "CONIN$"
                | "CONOUT$"
                | "CLOCK$"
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
            return Err(format!("ZIP contains Windows reserved device name `{raw}`"));
        }
    }
    Ok(trimmed.to_owned())
}

#[inline]
fn read_u16_le(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

#[inline]
fn read_u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data) in entries {
            let local_off = out.len() as u32;
            let name_b = name.as_bytes();
            let sz = data.len() as u32;
            // Local file header
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // crc unused by validator
            out.extend_from_slice(&sz.to_le_bytes());
            out.extend_from_slice(&sz.to_le_bytes());
            out.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_b);
            out.extend_from_slice(data);
            // Central directory header
            cd.extend_from_slice(&CD_SIG.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&sz.to_le_bytes());
            cd.extend_from_slice(&sz.to_le_bytes());
            cd.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&local_off.to_le_bytes());
            cd.extend_from_slice(name_b);
        }
        let cd_off = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        // EOCD
        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn accepts_clean_release_zip_and_blocks_traversal_and_duplicates() {
        let dir = std::env::temp_dir().join(format!("gh-upd-zip-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let ok_path = dir.join("ok.zip");
        std::fs::write(
            &ok_path,
            build_stored_zip(&[("notipop-vr.exe", b"MZ"), ("docs/readme.md", b"# Hi")]),
        )
        .unwrap();
        let names = validate_zip_archive(&ok_path).expect("clean zip should pass");
        assert_eq!(names, vec!["notipop-vr.exe", "docs/readme.md"]);

        let slip_path = dir.join("slip.zip");
        std::fs::write(&slip_path, build_stored_zip(&[("../evil.exe", b"x")])).unwrap();
        assert!(validate_zip_archive(&slip_path).is_err());

        let abs_path = dir.join("abs.zip");
        std::fs::write(&abs_path, build_stored_zip(&[("C:/evil.exe", b"x")])).unwrap();
        assert!(validate_zip_archive(&abs_path).is_err());

        let dup_path = dir.join("dup.zip");
        std::fs::write(
            &dup_path,
            build_stored_zip(&[("app.exe", b"a"), ("APP.EXE", b"b")]),
        )
        .unwrap();
        assert!(validate_zip_archive(&dup_path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_zip_pure_rust_verifies_crc_and_writes_files() {
        fn build_crc_zip(name: &str, data: &[u8], crc_override: Option<u32>) -> Vec<u8> {
            let mut out = Vec::new();
            let mut cd = Vec::new();
            let name_b = name.as_bytes();
            let sz = data.len() as u32;
            let crc = crc_override.unwrap_or_else(|| crc32_ieee(data));
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&sz.to_le_bytes());
            out.extend_from_slice(&sz.to_le_bytes());
            out.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_b);
            out.extend_from_slice(data);
            cd.extend_from_slice(&CD_SIG.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&sz.to_le_bytes());
            cd.extend_from_slice(&sz.to_le_bytes());
            cd.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(name_b);
            let cd_off = out.len() as u32;
            let cd_size = cd.len() as u32;
            out.extend_from_slice(&cd);
            out.extend_from_slice(&EOCD_SIG.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_off.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out
        }

        // Standard IEEE CRC-32 check vector ("123456789" -> 0xCBF43926).
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);

        let dir = std::env::temp_dir().join(format!("gh-upd-extract-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let good_zip = dir.join("good.zip");
        std::fs::write(&good_zip, build_crc_zip("sub/hello.txt", b"hello pure rust", None)).unwrap();
        let out_dir = dir.join("out");
        extract_zip_pure_rust(&good_zip, &out_dir).expect("valid zip extracts");
        assert_eq!(std::fs::read(out_dir.join("sub/hello.txt")).unwrap(), b"hello pure rust");

        let bad_zip = dir.join("bad_crc.zip");
        std::fs::write(
            &bad_zip,
            build_crc_zip("sub/hello.txt", b"hello pure rust", Some(0xDEAD_BEEF)),
        )
        .unwrap();
        assert!(extract_zip_pure_rust(&bad_zip, &out_dir).is_err());
        assert!(!out_dir.exists(), "partial dest_dir must be cleaned on error");

        // Verify reserved Windows device names and DEFLATE (method=8) extraction via miniz_oxide.
        assert!(validate_entry_path("CONIN$.txt").is_err());
        assert!(validate_entry_path("CLOCK$").is_err());

        let payload = b"hello deflate pure rust extraction check 1234567890!";
        let deflated = miniz_oxide::deflate::compress_to_vec(payload, 6);
        let crc = crc32_ieee(payload);
        let mut dz = Vec::new();
        let mut cd = Vec::new();
        let name_b = b"dir/deflated.txt";
        dz.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        dz.extend_from_slice(&20u16.to_le_bytes());
        dz.extend_from_slice(&0u16.to_le_bytes());
        dz.extend_from_slice(&8u16.to_le_bytes());
        dz.extend_from_slice(&0u32.to_le_bytes());
        dz.extend_from_slice(&crc.to_le_bytes());
        dz.extend_from_slice(&(deflated.len() as u32).to_le_bytes());
        dz.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        dz.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        dz.extend_from_slice(&0u16.to_le_bytes());
        dz.extend_from_slice(name_b);
        dz.extend_from_slice(&deflated);
        cd.extend_from_slice(&CD_SIG.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&8u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(deflated.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(name_b);
        let cd_off = dz.len() as u32;
        let cd_size = cd.len() as u32;
        dz.extend_from_slice(&cd);
        dz.extend_from_slice(&EOCD_SIG.to_le_bytes());
        dz.extend_from_slice(&0u16.to_le_bytes());
        dz.extend_from_slice(&0u16.to_le_bytes());
        dz.extend_from_slice(&1u16.to_le_bytes());
        dz.extend_from_slice(&1u16.to_le_bytes());
        dz.extend_from_slice(&cd_size.to_le_bytes());
        dz.extend_from_slice(&cd_off.to_le_bytes());
        dz.extend_from_slice(&0u16.to_le_bytes());
        let def_zip = dir.join("deflated.zip");
        std::fs::write(&def_zip, dz).unwrap();
        let def_out = dir.join("def_out");
        extract_zip_pure_rust(&def_zip, &def_out).expect("deflate zip extracts cleanly");
        assert_eq!(std::fs::read(def_out.join("dir/deflated.txt")).unwrap(), payload);

        // Reject stored entry with mismatched comp_size/uncomp_size.
        let mut mismatch_zip = build_crc_zip("bad.txt", b"abcdef", None);
        mismatch_zip[18..22].copy_from_slice(&4u32.to_le_bytes()); // lfh comp_size=4
        let cd_start = mismatch_zip.len() - 22 - (46 + 7);
        mismatch_zip[cd_start + 20..cd_start + 24].copy_from_slice(&4u32.to_le_bytes());
        let mm_path = dir.join("mismatch.zip");
        std::fs::write(&mm_path, mismatch_zip).unwrap();
        assert!(validate_zip_archive(&mm_path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
