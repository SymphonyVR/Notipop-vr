//! Privacy-safe extraction of per-notification custom images (e.g. Discord PFPs, VRCX avatars,
//! hero/inline images) from Windows' local `wpndatabase.db` toast XML store using the built-in
//! `C:\Windows\System32\winsqlite3.dll` (zero external SQLite crate, zero network access).
//!
//! Security & privacy invariants:
//! - Loads `winsqlite3.dll` strictly from `System32` (`LOAD_LIBRARY_SEARCH_SYSTEM32`).
//! - Opens `wpndatabase.db` strictly read-only (`SQLITE_OPEN_READONLY | SQLITE_OPEN_NOMUTEX`)
//!   with a short 50 ms busy timeout and closes immediately so Windows Push Notification Service
//!   WAL checkpoints are never blocked.
//! - Parses only `<image>` attributes from the toast XML; notification text is never retained or logged.
//! - Resolves only local drive file paths (`C:\...` or `file:///C:/...`); strictly rejects
//!   `http://`, `https://`, UNC network shares, `ms-appx://`, and `..` path traversal.
//! - Enforces hard size caps (256 KiB XML blob, 4 MiB image file) before allocating.

use std::path::{Component, Path, PathBuf};

use crate::platform::NotificationImage;

/// Maximum toast XML payload read from `wpndatabase.db` (256 KiB).
#[cfg(target_os = "windows")]
const MAX_TOAST_XML_BYTES: usize = 256 * 1024;
/// Maximum local image file size read into memory (4 MiB).
const MAX_IMAGE_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Parsed `<image>` candidate extracted from a Windows toast XML payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastImageCandidate {
    pub src: String,
    pub placement: ImagePlacement,
    pub circle_crop: bool,
}

/// Priority-ordered toast image placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ImagePlacement {
    /// `<image placement="appLogoOverride" .../>` (sender PFP / custom notification icon).
    AppLogoOverride = 0,
    /// `<image placement="hero" .../>` (banner image).
    Hero = 1,
    /// Inline `<image src="..."/>` without a `placement` attribute.
    Inline = 2,
}

impl ImagePlacement {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AppLogoOverride => "appLogoOverride",
            Self::Hero => "hero",
            Self::Inline => "inline",
        }
    }
}

/// Extracted custom image with privacy-safe placement metadata (no paths or text).
#[derive(Debug)]
pub struct ExtractedToastImage {
    pub image: NotificationImage,
    pub placement: ImagePlacement,
}

/// Query Windows `wpndatabase.db` for a notification's custom image (`appLogoOverride`, `hero`,
/// or inline `<image>`) and read the first valid local image file into memory.
#[cfg(target_os = "windows")]
pub fn extract_custom_notification_image(notification_id: u32) -> Option<ExtractedToastImage> {
    let xml = query_toast_xml_by_id(notification_id)?;
    extract_custom_image_from_xml(&xml)
}

/// Extract the highest-priority valid local `<image>` directly from an already-loaded toast XML
/// payload (avoids a second `wpndatabase.db` open when the caller already fetched `Payload`).
pub fn extract_custom_image_from_xml(xml: &str) -> Option<ExtractedToastImage> {
    let candidates = parse_toast_image_candidates(xml);
    for candidate in candidates {
        let Some(local_path) = resolve_local_image_path(&candidate.src) else {
            continue;
        };
        let Some(bytes) = read_local_image_bytes(&local_path) else {
            continue;
        };
        let key = content_icon_key(&bytes, candidate.circle_crop);
        return Some(ExtractedToastImage {
            image: NotificationImage::custom(key, bytes, candidate.circle_crop),
            placement: candidate.placement,
        });
    }
    None
}

/// Extract `(title, body)` text elements from Windows ToastGeneric XML without an XML crate.
///
/// Matches `<text ...>...</text>` elements (case-insensitively), skips XML comments, extracts
/// `<![CDATA[...]]>` text inside `<text>`, ignores `<text placement="attribution">`, unescapes
/// XML entities, and maps the first non-empty text node to `title` and subsequent ones to `body`
/// joined with `'\n'` (matching WinRT `ToastNotification::Visual::GetTextElements`).
pub fn parse_toast_text(xml: &str) -> (String, String) {
    let bytes = xml.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut title = String::new();
    let mut body = String::new();
    let mut scratch = String::new();

    while i < len {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"<!--") {
            if let Some(end) = find_subslice(&bytes[i + 4..], b"-->") {
                i = i + 4 + end + 3;
            } else {
                break;
            }
            continue;
        }
        if bytes[i..].starts_with(b"<![CDATA[") {
            if let Some(end) = find_subslice(&bytes[i + 9..], b"]]>") {
                i = i + 9 + end + 3;
            } else {
                break;
            }
            continue;
        }

        let tag_start = i + 1;
        if tag_start + 4 <= len
            && bytes[tag_start..tag_start + 4].eq_ignore_ascii_case(b"text")
            && (tag_start + 4 == len
                || matches!(bytes[tag_start + 4], b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>'))
        {
            let attr_start = tag_start + 4;
            let Some(tag_end) = find_tag_end(bytes, attr_start) else {
                break;
            };
            let attr_slice = &xml[attr_start..tag_end];
            // Skip self-closing `<text .../>`.
            if attr_slice.trim_end().ends_with('/') {
                i = tag_end + 1;
                continue;
            }
            let skip_attribution = is_attribution_text_attrs(attr_slice);
            let content_start = tag_end + 1;
            let Some((content_end, after_close)) = find_closing_text_tag(bytes, content_start) else {
                break;
            };
            if !skip_attribution {
                let raw_slice = &xml[content_start..content_end];
                let trimmed = if !raw_slice.contains('<') && !raw_slice.contains('&') {
                    raw_slice.trim()
                } else {
                    scratch.clear();
                    extract_text_inner_into(raw_slice, &mut scratch);
                    scratch.trim()
                };
                if !trimmed.is_empty() {
                    if title.is_empty() {
                        title.push_str(trimmed);
                    } else {
                        if !body.is_empty() {
                            body.push('\n');
                        }
                        body.push_str(trimmed);
                    }
                }
            }
            i = after_close;
            continue;
        }
        i += 1;
    }

    (title, body)
}

fn is_attribution_text_attrs(attr_slice: &str) -> bool {
    let bytes = attr_slice.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        while i < len && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b'=' | b'/' | b'>') {
            i += 1;
        }
        let name = &attr_slice[name_start..i];
        while i < len && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < len && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            let val_start = i;
            while i < len && bytes[i] != q {
                i += 1;
            }
            let slice = &attr_slice[val_start..i];
            if i < len {
                i += 1;
            }
            slice
        } else {
            let val_start = i;
            while i < len && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>') {
                i += 1;
            }
            &attr_slice[val_start..i]
        };
        if name.eq_ignore_ascii_case("placement") && val.trim().eq_ignore_ascii_case("attribution") {
            return true;
        }
    }
    false
}

fn find_closing_text_tag(bytes: &[u8], mut i: usize) -> Option<(usize, usize)> {
    let len = bytes.len();
    while i < len {
        if bytes[i] == b'<' {
            if bytes[i..].starts_with(b"<![CDATA[") {
                if let Some(end) = find_subslice(&bytes[i + 9..], b"]]>") {
                    i = i + 9 + end + 3;
                    continue;
                }
                return None;
            }
            if bytes[i..].starts_with(b"<!--") {
                if let Some(end) = find_subslice(&bytes[i + 4..], b"-->") {
                    i = i + 4 + end + 3;
                    continue;
                }
                return None;
            }
            if i + 6 <= len && bytes[i + 1] == b'/' && bytes[i + 2..i + 6].eq_ignore_ascii_case(b"text") {
                let mut close_end = i + 6;
                while close_end < len && matches!(bytes[close_end], b' ' | b'\t' | b'\r' | b'\n') {
                    close_end += 1;
                }
                if close_end < len && bytes[close_end] == b'>' {
                    return Some((i, close_end + 1));
                }
            }
        }
        i += 1;
    }
    None
}

fn extract_text_inner_into(raw: &str, out: &mut String) {
    if !raw.contains('<') {
        unescape_xml_entities_into(raw, out);
        return;
    }
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i] == b'<' {
            if bytes[i..].starts_with(b"<![CDATA[") {
                if let Some(end) = find_subslice(&bytes[i + 9..], b"]]>") {
                    out.push_str(&raw[i + 9..i + 9 + end]);
                    i = i + 9 + end + 3;
                    continue;
                }
                break;
            }
            if bytes[i..].starts_with(b"<!--") {
                if let Some(end) = find_subslice(&bytes[i + 4..], b"-->") {
                    i = i + 4 + end + 3;
                    continue;
                }
                break;
            }
            if let Some(gt) = bytes[i + 1..].iter().position(|&b| b == b'>') {
                i = i + 1 + gt + 1;
                continue;
            }
            break;
        }
        let next_lt = bytes[i..].iter().position(|&b| b == b'<').unwrap_or(len - i);
        unescape_xml_entities_into(&raw[i..i + next_lt], out);
        i += next_lt;
    }
}

/// One live toast row read from Windows' `wpndatabase.db` (strictly read-only).
///
/// Privacy invariant: [`std::fmt::Debug`] redacts `payload_xml` to its byte count so logs can
/// never accidentally print notification titles or message bodies.
#[cfg(target_os = "windows")]
#[derive(Clone)]
pub struct WpnToastRow {
    pub id: u32,
    pub arrival_time_100ns: i64,
    pub app_id: String,
    pub display_name: Option<String>,
    pub payload_xml: String,
}

#[cfg(target_os = "windows")]
impl std::fmt::Debug for WpnToastRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WpnToastRow")
            .field("id", &self.id)
            .field("arrival_time_100ns", &self.arrival_time_100ns)
            .field("app_id", &self.app_id)
            .field("has_display_name", &self.display_name.is_some())
            .field("payload_bytes", &self.payload_xml.len())
            .finish()
    }
}

/// Build a stable, privacy-safe content-addressed cache key (`"img:<fnv64_hex>"` or
/// `"img:<fnv64_hex>:c"` for circular-cropped avatars) so repeated notifications from the same
/// sender reuse one decoded `AppIcon` and GPU/CPU texture slot without leaking file paths.
pub fn content_icon_key(bytes: &[u8], circle_crop: bool) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    if circle_crop {
        format!("img:{h:016x}:c")
    } else {
        format!("img:{h:016x}")
    }
}

/// Extract and priority-sort `<image ...>` elements from Windows toast XML.
///
/// Pure Rust scanner with zero XML crate dependency: skips `<!-- ... -->` comments and
/// `<![CDATA[ ... ]]>`, matches `<image ...>` case-insensitively, unescapes XML entities,
/// and orders `appLogoOverride` > `hero` > inline while ignoring tile-only `peek` images.
pub fn parse_toast_image_candidates(xml: &str) -> Vec<ToastImageCandidate> {
    let bytes = xml.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < len {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"<!--") {
            if let Some(end) = find_subslice(&bytes[i + 4..], b"-->") {
                i = i + 4 + end + 3;
            } else {
                break;
            }
            continue;
        }
        if bytes[i..].starts_with(b"<![CDATA[") {
            if let Some(end) = find_subslice(&bytes[i + 9..], b"]]>") {
                i = i + 9 + end + 3;
            } else {
                break;
            }
            continue;
        }

        // Check for `<image` followed by whitespace or `/` or `>`.
        let tag_start = i + 1;
        if tag_start + 5 <= len
            && bytes[tag_start..tag_start + 5].eq_ignore_ascii_case(b"image")
            && (tag_start + 5 == len
                || matches!(bytes[tag_start + 5], b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>'))
        {
            let attr_start = tag_start + 5;
            if let Some(tag_end) = find_tag_end(bytes, attr_start) {
                if let Some(cand) = parse_image_tag_attrs(&xml[attr_start..tag_end]) {
                    out.push(cand);
                }
                i = tag_end + 1;
                continue;
            } else {
                break;
            }
        }
        i += 1;
    }

    // Stable sort preserves XML document order within the same placement tier.
    out.sort_by_key(|c| c.placement);
    out
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_tag_end(bytes: &[u8], mut i: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

fn parse_image_tag_attrs(attr_slice: &str) -> Option<ToastImageCandidate> {
    let bytes = attr_slice.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    let mut src: Option<String> = None;
    let mut placement_raw: Option<String> = None;
    let mut circle_crop = false;

    while i < len {
        while i < len && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len
            && !matches!(
                bytes[i],
                b' ' | b'\t' | b'\r' | b'\n' | b'=' | b'/' | b'>'
            )
        {
            i += 1;
        }
        let name = &attr_slice[name_start..i];

        while i < len && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            continue;
        }
        i += 1; // consume '='
        while i < len && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if i >= len {
            break;
        }

        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            let val_start = i;
            while i < len && bytes[i] != q {
                i += 1;
            }
            let slice = &attr_slice[val_start..i];
            if i < len {
                i += 1; // consume closing quote
            }
            unescape_xml_entities(slice)
        } else {
            let val_start = i;
            while i < len && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>') {
                i += 1;
            }
            unescape_xml_entities(&attr_slice[val_start..i])
        };

        if name.eq_ignore_ascii_case("src") {
            src = Some(val);
        } else if name.eq_ignore_ascii_case("placement") {
            placement_raw = Some(val);
        } else if name.eq_ignore_ascii_case("hint-crop") {
            circle_crop = val.trim().eq_ignore_ascii_case("circle");
        }
    }

    let src = src?.trim().to_owned();
    if src.is_empty() {
        return None;
    }

    let placement = match placement_raw.as_deref().map(str::trim) {
        Some(p) if p.eq_ignore_ascii_case("appLogoOverride") => ImagePlacement::AppLogoOverride,
        Some(p) if p.eq_ignore_ascii_case("hero") => ImagePlacement::Hero,
        None | Some("") => ImagePlacement::Inline,
        // Skip tile-only placements such as `peek`, `background`, `attribution`, etc.
        Some(_) => return None,
    };

    Some(ToastImageCandidate {
        src,
        placement,
        circle_crop,
    })
}

fn unescape_xml_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    unescape_xml_entities_into(input, &mut out);
    out
}

fn unescape_xml_entities_into(input: &str, out: &mut String) {
    if !input.contains('&') {
        out.push_str(input);
        return;
    }
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
}

/// Strictly resolve a Windows toast image `src` attribute to a local drive file path.
///
/// Accepts ONLY:
/// - Local drive paths (`C:\path\to\icon.png`, `C:/path/to/icon.png`)
/// - Local `file:///C:/path/to/icon.png` (and `file://localhost/C:/...`) URIs with UTF-8
///   percent-decoding and optional `?query` / `#fragment` stripped.
///
/// Rejects `http://`, `https://`, `ms-appx://`, `ms-appdata://`, `data:`, UNC network shares
/// (`\\server\share` or `file://server/...`), and any `..` traversal component.
pub fn resolve_local_image_path(src: &str) -> Option<PathBuf> {
    let trimmed = src.trim();
    if trimmed.is_empty() {
        return None;
    }

    let raw_path = if let Some(uri_rest) = strip_ascii_prefix(trimmed, "file://") {
        // Strip optional `?query` or `#fragment` from URI.
        let path_part = uri_rest
            .split(&['?', '#'][..])
            .next()
            .unwrap_or(uri_rest);
        // Accept `file:///C:/...` or `file://localhost/C:/...` ONLY (reject remote UNC hosts).
        let after_host = if let Some(local) = path_part.strip_prefix('/') {
            local
        } else {
            strip_ascii_prefix(path_part, "localhost/")?
        };
        let decoded = percent_decode_utf8(after_host)?;
        decoded.replace('/', "\\")
    } else if trimmed.contains("://")
        || trimmed.starts_with("\\\\")
        || trimmed.starts_with("//")
        || strip_ascii_prefix(trimmed, "data:").is_some()
    {
        return None;
    } else {
        trimmed.replace('/', "\\")
    };

    // Must be a local Windows drive-rooted path (`X:\...`), never relative or UNC.
    let raw_bytes = raw_path.as_bytes();
    if raw_bytes.len() < 4
        || !raw_bytes[0].is_ascii_alphabetic()
        || raw_bytes[1] != b':'
        || raw_bytes[2] != b'\\'
    {
        return None;
    }

    let path = PathBuf::from(&raw_path);
    // Reject any `..` parent traversal component.
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    Some(path)
}

fn strip_ascii_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Read a bounded local image file (1 B ..= 4 MiB, regular file only).
pub fn read_local_image_bytes(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    if len == 0 || len > MAX_IMAGE_FILE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() || (bytes.len() as u64) > MAX_IMAGE_FILE_BYTES {
        return None;
    }
    Some(bytes)
}

#[cfg(target_os = "windows")]
mod sqlite_ffi {
    use std::collections::HashSet;
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::path::PathBuf;
    use std::ptr;
    use std::sync::OnceLock;

    use super::MAX_TOAST_XML_BYTES;

    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    const SQLITE_OK: c_int = 0;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_DONE: c_int = 101;
    const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
    const SQLITE_OPEN_NOMUTEX: c_int = 0x0000_8000;

    type HModule = *mut c_void;
    type FarProc = *const c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(lp_lib_file_name: *const u16, h_file: *mut c_void, dw_flags: u32)
        -> HModule;
        fn GetProcAddress(h_module: HModule, lp_proc_name: *const c_char) -> FarProc;
    }

    type FnOpenV2 =
        unsafe extern "system" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
    type FnClose = unsafe extern "system" fn(*mut c_void) -> c_int;
    type FnBusyTimeout = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
    type FnPrepareV2 = unsafe extern "system" fn(
        *mut c_void,
        *const c_char,
        c_int,
        *mut *mut c_void,
        *mut *const c_char,
    ) -> c_int;
    type FnBindInt64 = unsafe extern "system" fn(*mut c_void, c_int, i64) -> c_int;
    type FnStep = unsafe extern "system" fn(*mut c_void) -> c_int;
    type FnColumnInt64 = unsafe extern "system" fn(*mut c_void, c_int) -> i64;
    type FnColumnBlob = unsafe extern "system" fn(*mut c_void, c_int) -> *const u8;
    type FnColumnBytes = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
    type FnFinalize = unsafe extern "system" fn(*mut c_void) -> c_int;

    /// Process-lifetime table of resolved `C:\Windows\System32\winsqlite3.dll` entrypoints.
    struct WinSqliteApi {
        // Module intentionally kept loaded for process lifetime inside `OnceLock`.
        _module: HModule,
        open_v2: FnOpenV2,
        close: FnClose,
        busy_timeout: FnBusyTimeout,
        prepare_v2: FnPrepareV2,
        bind_int64: FnBindInt64,
        step: FnStep,
        column_int64: FnColumnInt64,
        column_blob: FnColumnBlob,
        column_bytes: FnColumnBytes,
        finalize: FnFinalize,
    }

    // SAFETY: `WinSqliteApi` holds immutable function pointers to `winsqlite3.dll` loaded once
    // for the process lifetime; each query opens and closes its own unshared `sqlite3*` handle.
    unsafe impl Send for WinSqliteApi {}
    unsafe impl Sync for WinSqliteApi {}

    static WINSQLITE: OnceLock<Option<WinSqliteApi>> = OnceLock::new();

    unsafe fn load_sym<T: Copy>(module: HModule, name: &'static [u8]) -> Option<T> {
        // SAFETY: Caller passes a valid NUL-terminated ASCII symbol name and loaded module handle.
        let ptr = unsafe { GetProcAddress(module, name.as_ptr().cast::<c_char>()) };
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `T` is a `Copy` `extern "system" fn` pointer matching `winsqlite3.dll` ABI.
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }

    fn winsqlite_api() -> Option<&'static WinSqliteApi> {
        WINSQLITE
            .get_or_init(|| {
                let dll_wide: Vec<u16> = "winsqlite3.dll\0".encode_utf16().collect();
                // SAFETY: `LOAD_LIBRARY_SEARCH_SYSTEM32` loads only from Windows System32.
                let module = unsafe {
                    LoadLibraryExW(dll_wide.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32)
                };
                if module.is_null() {
                    return None;
                }
                // SAFETY: All symbols match standard `winsqlite3.h` (`SQLITE_API` = `WINAPI`).
                unsafe {
                    Some(WinSqliteApi {
                        _module: module,
                        open_v2: load_sym(module, b"sqlite3_open_v2\0")?,
                        close: load_sym(module, b"sqlite3_close\0")?,
                        busy_timeout: load_sym(module, b"sqlite3_busy_timeout\0")?,
                        prepare_v2: load_sym(module, b"sqlite3_prepare_v2\0")?,
                        bind_int64: load_sym(module, b"sqlite3_bind_int64\0")?,
                        step: load_sym(module, b"sqlite3_step\0")?,
                        column_int64: load_sym(module, b"sqlite3_column_int64\0")?,
                        column_blob: load_sym(module, b"sqlite3_column_blob\0")?,
                        column_bytes: load_sym(module, b"sqlite3_column_bytes\0")?,
                        finalize: load_sym(module, b"sqlite3_finalize\0")?,
                    })
                }
            })
            .as_ref()
    }

    struct SqliteDbGuard {
        api: &'static WinSqliteApi,
        db: *mut c_void,
    }

    impl Drop for SqliteDbGuard {
        fn drop(&mut self) {
            if !self.db.is_null() {
                // SAFETY: `self.db` was returned by `sqlite3_open_v2` and is closed exactly once.
                unsafe {
                    (self.api.close)(self.db);
                }
            }
        }
    }

    struct SqliteStmtGuard {
        api: &'static WinSqliteApi,
        stmt: *mut c_void,
    }

    impl Drop for SqliteStmtGuard {
        fn drop(&mut self) {
            if !self.stmt.is_null() {
                // SAFETY: `self.stmt` was prepared by `sqlite3_prepare_v2` and finalized before db close.
                unsafe {
                    (self.api.finalize)(self.stmt);
                }
            }
        }
    }

    pub fn wpndatabase_dir() -> Option<PathBuf> {
        let local_app_data = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())?;
        let dir = PathBuf::from(local_app_data)
            .join("Microsoft")
            .join("Windows")
            .join("Notifications");
        dir.is_dir().then_some(dir)
    }

    /// Expected `wpndatabase.db` path computed once without filesystem I/O so callers can
    /// cache the `PathBuf` and probe `path.is_file()` with zero repeated allocations.
    pub fn wpndatabase_expected_path() -> Option<PathBuf> {
        let local_app_data = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())?;
        Some(
            PathBuf::from(local_app_data)
                .join("Microsoft")
                .join("Windows")
                .join("Notifications")
                .join("wpndatabase.db"),
        )
    }

    pub fn wpndatabase_path() -> Option<PathBuf> {
        let path = wpndatabase_expected_path()?;
        path.is_file().then_some(path)
    }

    pub fn wpndatabase_path_cstr() -> Option<CString> {
        let db_path = wpndatabase_path()?;
        CString::new(db_path.to_str()?).ok()
    }

    /// Cheap O(1) availability check for `System32\winsqlite3.dll` (cached in `OnceLock`).
    pub fn is_winsqlite_available() -> bool {
        winsqlite_api().is_some()
    }

    /// Cheap live availability probe for the portable `wpndatabase.db` watcher.
    pub fn is_wpndb_available() -> bool {
        is_winsqlite_available() && wpndatabase_path().is_some()
    }

    fn open_wpndb_readonly_cstr(path_cstr: &CStr, busy_ms: c_int) -> Option<SqliteDbGuard> {
        let api = winsqlite_api()?;
        let mut db: *mut c_void = ptr::null_mut();
        // SAFETY: Valid UTF-8 CStr path, read-only open flags, output pointer valid.
        let rc = unsafe {
            (api.open_v2)(
                path_cstr.as_ptr(),
                &mut db,
                SQLITE_OPEN_READONLY | SQLITE_OPEN_NOMUTEX,
                ptr::null(),
            )
        };
        // Guard even on failure: SQLite can allocate a handle when `sqlite3_open_v2` fails.
        let db_guard = SqliteDbGuard { api, db };
        if rc != SQLITE_OK || db_guard.db.is_null() {
            return None;
        }
        // SAFETY: Valid open SQLite connection handle.
        unsafe {
            (api.busy_timeout)(db_guard.db, busy_ms);
        }
        Some(db_guard)
    }

    fn open_wpndb_readonly(busy_ms: c_int) -> Option<SqliteDbGuard> {
        let path_cstr = wpndatabase_path_cstr()?;
        open_wpndb_readonly_cstr(&path_cstr, busy_ms)
    }

    fn read_bounded_utf8_col(stmt: &SqliteStmtGuard, col: c_int, max_bytes: usize) -> Option<String> {
        // Call `column_blob` BEFORE `column_bytes` per SQLite API guidance so pointer and byte count
        // stay strictly paired even if SQLite converts internal representations.
        // SAFETY: Caller invokes only when `sqlite3_step` returned `SQLITE_ROW`.
        let ptr = unsafe { (stmt.api.column_blob)(stmt.stmt, col) };
        if ptr.is_null() {
            return None;
        }
        // SAFETY: Valid row after `column_blob`.
        let byte_len = unsafe { (stmt.api.column_bytes)(stmt.stmt, col) };
        if byte_len <= 0 || (byte_len as usize) > max_bytes {
            return None;
        }
        // SAFETY: `ptr` points to `byte_len` readable bytes owned by SQLite for this row.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, byte_len as usize) };
        Some(String::from_utf8_lossy(bytes).into_owned())
    }

    /// Short-lived read-only SQLite session over `wpndatabase.db`.
    ///
    /// Allows executing multiple queries in one wakeup on a single `sqlite3*` handle, then closes
    /// immediately on `Drop` so `WpnUserService` WAL checkpoints are never blocked.
    pub struct WpnDbSession {
        db: SqliteDbGuard,
    }

    /// Summary returned by streaming SQLite toast queries so callers can advance watermarks
    /// past oversized/skipped rows without ever spinning on a non-advancing batch.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct StreamBatchSummary {
        pub rows_scanned: usize,
        pub max_id_seen: u32,
    }

    impl WpnDbSession {
        pub fn open(busy_ms: c_int) -> Option<Self> {
            Some(Self {
                db: open_wpndb_readonly(busy_ms)?,
            })
        }

        pub fn open_cached(path_cstr: &CStr, busy_ms: c_int) -> Option<Self> {
            Some(Self {
                db: open_wpndb_readonly_cstr(path_cstr, busy_ms)?,
            })
        }

        /// Query the current maximum live toast `Id` (or `0` when no live toasts exist).
        pub fn query_max_toast_id(&self) -> Option<u32> {
            const SQL: &[u8] =
                b"SELECT COALESCE(MAX(Id), 0) FROM Notification WHERE Type = 'toast'\0";
            let mut stmt: *mut c_void = ptr::null_mut();
            let prep_rc = unsafe {
                (self.db.api.prepare_v2)(
                    self.db.db,
                    SQL.as_ptr().cast::<c_char>(),
                    -1,
                    &mut stmt,
                    ptr::null_mut(),
                )
            };
            let stmt_guard = SqliteStmtGuard {
                api: self.db.api,
                stmt,
            };
            if prep_rc != SQLITE_OK || stmt_guard.stmt.is_null() {
                return None;
            }
            if unsafe { (stmt_guard.api.step)(stmt_guard.stmt) } != SQLITE_ROW {
                return None;
            }
            let max_id = unsafe { (stmt_guard.api.column_int64)(stmt_guard.stmt, 0) };
            u32::try_from(max_id.max(0)).ok()
        }

        /// Populate `out` with all live toast `Id`s (up to 1024). Returns `true` ONLY when
        /// SQLite finished cleanly with `SQLITE_DONE` (preventing false removals on lock/error).
        pub fn query_live_toast_ids_into(&self, out: &mut HashSet<u32>) -> bool {
            out.clear();
            const SQL: &[u8] =
                b"SELECT Id FROM Notification WHERE Type = 'toast' ORDER BY Id DESC LIMIT 1024\0";
            let mut stmt: *mut c_void = ptr::null_mut();
            let prep_rc = unsafe {
                (self.db.api.prepare_v2)(
                    self.db.db,
                    SQL.as_ptr().cast::<c_char>(),
                    -1,
                    &mut stmt,
                    ptr::null_mut(),
                )
            };
            let stmt_guard = SqliteStmtGuard {
                api: self.db.api,
                stmt,
            };
            if prep_rc != SQLITE_OK || stmt_guard.stmt.is_null() {
                return false;
            }
            loop {
                let rc = unsafe { (stmt_guard.api.step)(stmt_guard.stmt) };
                if rc == SQLITE_ROW {
                    let raw = unsafe { (stmt_guard.api.column_int64)(stmt_guard.stmt, 0) };
                    if let Ok(id) = u32::try_from(raw) {
                        out.insert(id);
                    }
                } else {
                    return rc == SQLITE_DONE;
                }
            }
        }

        /// Stream newly arrived live toasts (`Id > after_id`, ascending) one row at a time so at
        /// most ONE `payload_xml` (`<= 256 KiB`) is resident in memory at once.
        ///
        /// Returns `Some(StreamBatchSummary)` on `SQLITE_DONE` (or if `on_row` returned `false`
        /// to stop early), and `None` on SQLite lock/error. `max_id_seen` advances even past rows
        /// whose `Payload` exceeded `MAX_TOAST_XML_BYTES` so oversized rows never stall newer toasts.
        pub fn for_each_new_toast_since(
            &self,
            after_id: u32,
            limit: usize,
            on_row: impl FnMut(super::WpnToastRow) -> bool,
        ) -> Option<StreamBatchSummary> {
            const SQL: &[u8] = b"\
SELECT n.Id, n.ArrivalTime, COALESCE(h.PrimaryId, ''), \
(SELECT a.AssetValue FROM HandlerAssets a WHERE a.HandlerId = n.HandlerId AND a.AssetKey = 'DisplayName' LIMIT 1), \
n.Payload \
FROM Notification n \
LEFT JOIN NotificationHandler h ON h.RecordId = n.HandlerId \
WHERE n.Type = 'toast' AND n.Id > ?1 AND n.Payload IS NOT NULL \
ORDER BY n.Id ASC LIMIT ?2\0";
            stream_toast_rows(&self.db, SQL, Some(i64::from(after_id)), limit.clamp(1, 128) as i64, on_row)
        }

        /// Stream up to `limit` most recent live toasts (newest first) one row at a time.
        pub fn for_each_recent_toast(
            &self,
            limit: usize,
            on_row: impl FnMut(super::WpnToastRow) -> bool,
        ) -> Option<StreamBatchSummary> {
            const SQL: &[u8] = b"\
SELECT n.Id, n.ArrivalTime, COALESCE(h.PrimaryId, ''), \
(SELECT a.AssetValue FROM HandlerAssets a WHERE a.HandlerId = n.HandlerId AND a.AssetKey = 'DisplayName' LIMIT 1), \
n.Payload \
FROM Notification n \
LEFT JOIN NotificationHandler h ON h.RecordId = n.HandlerId \
WHERE n.Type = 'toast' AND n.Payload IS NOT NULL \
ORDER BY n.Id DESC LIMIT ?1\0";
            stream_toast_rows(&self.db, SQL, None, limit.clamp(1, 128) as i64, on_row)
        }
    }

    /// Query the raw toast XML payload for `notification_id` from Windows `wpndatabase.db`.
    /// Opens read-only and closes immediately so WAL checkpointing is never obstructed.
    pub fn query_toast_xml_by_id(notification_id: u32) -> Option<String> {
        let db_guard = open_wpndb_readonly(50)?;

        const SQL: &[u8] =
            b"SELECT Payload FROM Notification WHERE Id = ?1 AND Payload IS NOT NULL ORDER BY ArrivalTime DESC LIMIT 1\0";
        let mut stmt: *mut c_void = ptr::null_mut();
        // SAFETY: `SQL` is NUL-terminated UTF-8, `stmt` receives the prepared statement.
        let prep_rc = unsafe {
            (db_guard.api.prepare_v2)(
                db_guard.db,
                SQL.as_ptr().cast::<c_char>(),
                -1,
                &mut stmt,
                ptr::null_mut(),
            )
        };
        let stmt_guard = SqliteStmtGuard {
            api: db_guard.api,
            stmt,
        };
        if prep_rc != SQLITE_OK || stmt_guard.stmt.is_null() {
            return None;
        }

        // SAFETY: Valid prepared statement; parameter index 1 matches `?1`.
        let bind_rc =
            unsafe { (stmt_guard.api.bind_int64)(stmt_guard.stmt, 1, i64::from(notification_id)) };
        if bind_rc != SQLITE_OK {
            return None;
        }

        // SAFETY: Valid prepared statement bound with parameter 1.
        if unsafe { (stmt_guard.api.step)(stmt_guard.stmt) } != SQLITE_ROW {
            return None;
        }

        read_bounded_utf8_col(&stmt_guard, 0, MAX_TOAST_XML_BYTES)
    }

    /// Query the current maximum live toast `Id` (or `0` when no live toasts exist).
    pub fn query_max_toast_id() -> Option<u32> {
        WpnDbSession::open(100)?.query_max_toast_id()
    }

    fn stream_toast_rows(
        db_guard: &SqliteDbGuard,
        sql: &'static [u8],
        after_id: Option<i64>,
        limit: i64,
        mut on_row: impl FnMut(super::WpnToastRow) -> bool,
    ) -> Option<StreamBatchSummary> {
        let mut stmt: *mut c_void = ptr::null_mut();
        let prep_rc = unsafe {
            (db_guard.api.prepare_v2)(
                db_guard.db,
                sql.as_ptr().cast::<c_char>(),
                -1,
                &mut stmt,
                ptr::null_mut(),
            )
        };
        let stmt_guard = SqliteStmtGuard {
            api: db_guard.api,
            stmt,
        };
        if prep_rc != SQLITE_OK || stmt_guard.stmt.is_null() {
            return None;
        }

        if let Some(after) = after_id {
            if unsafe { (stmt_guard.api.bind_int64)(stmt_guard.stmt, 1, after) } != SQLITE_OK {
                return None;
            }
            if unsafe { (stmt_guard.api.bind_int64)(stmt_guard.stmt, 2, limit) } != SQLITE_OK {
                return None;
            }
        } else if unsafe { (stmt_guard.api.bind_int64)(stmt_guard.stmt, 1, limit) } != SQLITE_OK {
            return None;
        }

        let mut rows_scanned = 0usize;
        let mut max_id_seen = 0u32;
        loop {
            let rc = unsafe { (stmt_guard.api.step)(stmt_guard.stmt) };
            if rc == SQLITE_ROW {
                rows_scanned += 1;
                let raw_id = unsafe { (stmt_guard.api.column_int64)(stmt_guard.stmt, 0) };
                let Ok(id) = u32::try_from(raw_id) else {
                    continue;
                };
                if id > max_id_seen {
                    max_id_seen = id;
                }
                let arrival_time_100ns = unsafe { (stmt_guard.api.column_int64)(stmt_guard.stmt, 1) };
                let app_id = read_bounded_utf8_col(&stmt_guard, 2, 512).unwrap_or_default();
                let display_name = read_bounded_utf8_col(&stmt_guard, 3, 256);
                let Some(payload_xml) = read_bounded_utf8_col(&stmt_guard, 4, MAX_TOAST_XML_BYTES)
                else {
                    continue;
                };
                if !on_row(super::WpnToastRow {
                    id,
                    arrival_time_100ns,
                    app_id,
                    display_name,
                    payload_xml,
                }) {
                    return Some(StreamBatchSummary {
                        rows_scanned,
                        max_id_seen,
                    });
                }
            } else if rc == SQLITE_DONE {
                return Some(StreamBatchSummary {
                    rows_scanned,
                    max_id_seen,
                });
            } else {
                return None;
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use sqlite_ffi::{
    StreamBatchSummary, WpnDbSession, is_winsqlite_available, is_wpndb_available,
    query_max_toast_id, query_toast_xml_by_id, wpndatabase_dir, wpndatabase_expected_path,
    wpndatabase_path, wpndatabase_path_cstr,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_toast_images_with_precedence_crop_entities_and_comment_skipping() {
        let xml = r#"
            <toast>
              <!-- <image placement="appLogoOverride" src="C:\ignored\comment.png"/> -->
              <visual>
                <binding template="ToastGeneric">
                  <text>Sender</text>
                  <image src="C:\Users\Test\inline.png"/>
                  <image placement="peek" src="Assets/Square150x150Logo.png"/>
                  <image placement="hero" src="file:///C:/Users/Test/hero%20banner.png"/>
                  <image placement='appLogoOverride' hint-crop='circle' src='C:\Users\A &amp; B\avatar.png'/>
                </binding>
              </visual>
            </toast>
        "#;

        let cands = parse_toast_image_candidates(xml);
        assert_eq!(cands.len(), 3);
        assert_eq!(cands[0].placement, ImagePlacement::AppLogoOverride);
        assert!(cands[0].circle_crop);
        assert_eq!(cands[0].src, r"C:\Users\A & B\avatar.png");

        assert_eq!(cands[1].placement, ImagePlacement::Hero);
        assert!(!cands[1].circle_crop);
        assert_eq!(cands[1].src, "file:///C:/Users/Test/hero%20banner.png");

        assert_eq!(cands[2].placement, ImagePlacement::Inline);
        assert_eq!(cands[2].src, r"C:\Users\Test\inline.png");
    }

    #[test]
    fn resolves_only_safe_local_drive_paths_and_rejects_network_or_traversal() {
        assert_eq!(
            resolve_local_image_path(r"C:\Users\Erick\AppData\Local\Temp\pfp.png"),
            Some(PathBuf::from(r"C:\Users\Erick\AppData\Local\Temp\pfp.png"))
        );
        assert_eq!(
            resolve_local_image_path("file:///C:/Users/My%20User/avatar.png?v=1"),
            Some(PathBuf::from(r"C:\Users\My User\avatar.png"))
        );
        assert_eq!(
            resolve_local_image_path("file://localhost/D:/Icons/%E3%83%86%E3%82%B9%E3%83%88.png"),
            Some(PathBuf::from("D:\\Icons\\テスト.png"))
        );

        // Must reject remote HTTP/HTTPS, UNC shares, relative/appx assets, data URIs, and `..`.
        for rejected in [
            "https://cdn.discordapp.com/avatars/123/abc.png",
            "http://example.com/icon.png",
            r"\\evil-server\share\icon.png",
            "file://evil-server/share/icon.png",
            "ms-appx:///Assets/Logo.png",
            "ms-appdata:///local/icon.png",
            "Assets/Images/MyDay.png",
            "data:image/png;base64,AAAA",
            r"C:\Users\Erick\..\..\Windows\System32\cmd.exe",
            "file:///C:/Users/Erick/../secret.png",
        ] {
            assert_eq!(
                resolve_local_image_path(rejected),
                None,
                "expected rejection for `{rejected}`"
            );
        }
    }

    #[test]
    fn content_icon_key_distinguishes_bytes_and_circle_crop() {
        let a = content_icon_key(b"avatar-alex", false);
        let a_circle = content_icon_key(b"avatar-alex", true);
        let b = content_icon_key(b"avatar-bob", false);
        assert_ne!(a, a_circle);
        assert_ne!(a, b);
        assert!(a.starts_with("img:"));
        assert!(a_circle.ends_with(":c"));
    }

    #[test]
    fn parses_toast_text_with_entities_cdata_comments_and_skips_attribution() {
        let xml = r#"
            <toast>
              <!-- <text>Ignored Comment</text> -->
              <visual>
                <binding template="ToastGeneric">
                  <text id="1">Alex &amp; Sam</text>
                  <text><![CDATA[Are you joining <VR> tonight?]]></text>
                  <text>Room opens in 5m.</text>
                  <text placement="attribution">via Discord</text>
                  <text/>
                </binding>
              </visual>
            </toast>
        "#;

        let (title, body) = parse_toast_text(xml);
        assert_eq!(title, "Alex & Sam");
        assert_eq!(body, "Are you joining <VR> tonight?\nRoom opens in 5m.");

        // Malformed / unclosed tags & multibyte UTF-8 must terminate cleanly without panic.
        assert_eq!(parse_toast_text("<toast><text>日本語🎉"), ("".into(), "".into()));
        assert_eq!(
            parse_toast_text("<toast><text>Valid 日本語</text><text>Unclosed"),
            ("Valid 日本語".into(), "".into())
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn wpn_toast_row_debug_redacts_payload_xml() {
        let row = WpnToastRow {
            id: 77,
            arrival_time_100ns: 123,
            app_id: "com.discord".into(),
            display_name: Some("Discord".into()),
            payload_xml: "<toast><text>SuperSecretTitle</text><text>PrivateBody</text></toast>"
                .into(),
        };
        let dbg = format!("{row:?}");
        assert!(!dbg.contains("SuperSecretTitle"));
        assert!(!dbg.contains("PrivateBody"));
        assert!(dbg.contains("payload_bytes"));
    }
}
