//! HTTPS-only HTTP client backed by Windows WinHTTP (`winhttp.dll`) with strict host allowlisting,
//! manual redirect validation, TLS 1.2+, bounded timeouts, and bounded response sizes.

use std::fs::File;
use std::io::Write;
use std::path::Path;

pub const DEFAULT_ALLOWED_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
    "codeload.github.com",
];

const MAX_REDIRECTS: usize = 6;

/// Parsed strict HTTPS URL (`https://host[:port]/path[?query]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpsUrl {
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

impl HttpsUrl {
    pub fn parse_and_validate(raw: &str, allowed_hosts: &[&str]) -> Result<Self, String> {
        let trimmed = raw.trim();
        let rest = trimmed
            .strip_prefix("https://")
            .ok_or_else(|| format!("refusing non-HTTPS URL `{trimmed}`"))?;
        let (authority, path_and_query) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(format!("invalid URL authority in `{trimmed}`"));
        }
        // Strip URL fragment if present.
        let path_and_query = path_and_query
            .split_once('#')
            .map_or(path_and_query, |(p, _)| p);
        if path_and_query
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err(format!("invalid control or whitespace byte in URL `{trimmed}`"));
        }

        let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
            let parsed_port = p
                .parse::<u16>()
                .map_err(|_| format!("invalid URL port in `{trimmed}`"))?;
            if parsed_port == 0 {
                return Err("URL port cannot be zero".to_owned());
            }
            (h, parsed_port)
        } else {
            (authority, 443)
        };

        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        {
            return Err(format!("invalid URL host `{host}`"));
        }

        let host_allowed = allowed_hosts
            .iter()
            .any(|allowed| host.eq_ignore_ascii_case(allowed));
        if !host_allowed {
            return Err(format!("refusing redirect/request to disallowed host `{host}`"));
        }

        Ok(Self {
            host: host.to_ascii_lowercase(),
            port,
            path_and_query: path_and_query.to_owned(),
        })
    }
}

/// Fetch an HTTPS URL fully into memory (bounded by `max_bytes`).
#[cfg(target_os = "windows")]
pub fn get_bytes(
    url: &str,
    user_agent: &str,
    extra_headers: &str,
    allowed_hosts: &[&str],
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut total_written = 0u64;
    get_to_sink(
        url,
        user_agent,
        extra_headers,
        allowed_hosts,
        max_bytes as u64,
        |chunk, _expected| {
            total_written += chunk.len() as u64;
            out.extend_from_slice(chunk);
            Ok(())
        },
        |_done, _total| {},
    )?;
    let _ = total_written;
    Ok(out)
}

/// Stream an HTTPS URL directly to disk (`dest_path`), reporting `(downloaded, total_opt)`.
#[cfg(target_os = "windows")]
pub fn download_to_file<F>(
    url: &str,
    dest_path: &Path,
    user_agent: &str,
    allowed_hosts: &[&str],
    max_bytes: u64,
    on_progress: F,
) -> Result<u64, String>
where
    F: FnMut(u64, Option<u64>),
{
    let mut file = File::create(dest_path)
        .map_err(|e| format!("failed to create download file {}: {e}", dest_path.display()))?;
    let mut written = 0u64;
    let res = get_to_sink(
        url,
        user_agent,
        "",
        allowed_hosts,
        max_bytes,
        |chunk, _expected| {
            file.write_all(chunk)
                .map_err(|e| format!("failed writing download file: {e}"))?;
            written += chunk.len() as u64;
            Ok(())
        },
        on_progress,
    );
    if let Err(err) = res {
        drop(file);
        let _ = std::fs::remove_file(dest_path);
        return Err(err);
    }
    file.sync_all()
        .map_err(|e| format!("failed flushing download file: {e}"))?;
    Ok(written)
}

#[cfg(not(target_os = "windows"))]
pub fn get_bytes(
    _url: &str,
    _user_agent: &str,
    _extra_headers: &str,
    _allowed_hosts: &[&str],
    _max_bytes: usize,
) -> Result<Vec<u8>, String> {
    Err("HTTPS client is currently implemented for Windows WinHTTP only".to_owned())
}

#[cfg(not(target_os = "windows"))]
pub fn download_to_file<F>(
    _url: &str,
    _dest_path: &Path,
    _user_agent: &str,
    _allowed_hosts: &[&str],
    _max_bytes: u64,
    _on_progress: F,
) -> Result<u64, String>
where
    F: FnMut(u64, Option<u64>),
{
    Err("HTTPS client is currently implemented for Windows WinHTTP only".to_owned())
}

#[cfg(target_os = "windows")]
mod winhttp {
    use std::ffi::c_void;
    use std::ptr;

    use super::{HttpsUrl, MAX_REDIRECTS};

    type HInternet = *mut c_void;

    const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_OPTION_DISABLE_FEATURE: u32 = 63;
    const WINHTTP_DISABLE_REDIRECTS: u32 = 0x0000_0002;
    const WINHTTP_OPTION_SECURE_PROTOCOLS: u32 = 84;
    const WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2: u32 = 0x0000_0800;
    const WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3: u32 = 0x0000_2000;

    const WINHTTP_QUERY_CONTENT_LENGTH: u32 = 5;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_LOCATION: u32 = 33;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
    const WINHTTP_HEADER_NAME_BY_INDEX: *const u16 = ptr::null();
    const WINHTTP_NO_HEADER_INDEX: *mut u32 = ptr::null_mut();

    #[link(name = "winhttp")]
    unsafe extern "system" {
        fn WinHttpOpen(
            psz_agent_w: *const u16,
            dw_access_type: u32,
            psz_proxy_w: *const u16,
            psz_proxy_bypass_w: *const u16,
            dw_flags: u32,
        ) -> HInternet;
        fn WinHttpSetTimeouts(
            h_internet: HInternet,
            n_resolve_timeout: i32,
            n_connect_timeout: i32,
            n_send_timeout: i32,
            n_receive_timeout: i32,
        ) -> i32;
        fn WinHttpSetOption(
            h_internet: HInternet,
            dw_option: u32,
            lp_buffer: *const c_void,
            dw_buffer_length: u32,
        ) -> i32;
        fn WinHttpConnect(
            h_session: HInternet,
            pswz_server_name: *const u16,
            n_server_port: u16,
            dw_reserved: u32,
        ) -> HInternet;
        fn WinHttpOpenRequest(
            h_connect: HInternet,
            pwsz_verb: *const u16,
            pwsz_object_name: *const u16,
            pwsz_version: *const u16,
            pwsz_referrer: *const u16,
            ppwsz_accept_types: *const *const u16,
            dw_flags: u32,
        ) -> HInternet;
        fn WinHttpSendRequest(
            h_request: HInternet,
            lpsz_headers: *const u16,
            dw_headers_length: u32,
            lp_optional: *const c_void,
            dw_optional_length: u32,
            dw_total_length: u32,
            dw_context: usize,
        ) -> i32;
        fn WinHttpReceiveResponse(h_request: HInternet, lp_reserved: *mut c_void) -> i32;
        fn WinHttpQueryHeaders(
            h_request: HInternet,
            dw_info_level: u32,
            pwsz_name: *const u16,
            lp_buffer: *mut c_void,
            lpdw_buffer_length: *mut u32,
            lpdw_index: *mut u32,
        ) -> i32;
        fn WinHttpReadData(
            h_request: HInternet,
            lp_buffer: *mut c_void,
            dw_number_of_bytes_to_read: u32,
            lpdw_number_of_bytes_read: *mut u32,
        ) -> i32;
        fn WinHttpCloseHandle(h_internet: HInternet) -> i32;
    }

    struct Handle(HInternet);

    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a live WinHTTP handle owned exclusively by this wrapper.
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    fn wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn last_win32_error() -> u32 {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetLastError() -> u32;
        }
        // SAFETY: Reads thread-local Win32 error code immediately after a failed WinHTTP call.
        unsafe { GetLastError() }
    }

    fn query_header_string(req: HInternet, query: u32) -> Option<String> {
        let mut len: u32 = 0;
        // SAFETY: Querying with null buffer retrieves required byte length.
        unsafe {
            WinHttpQueryHeaders(
                req,
                query,
                WINHTTP_HEADER_NAME_BY_INDEX,
                ptr::null_mut(),
                &mut len,
                WINHTTP_NO_HEADER_INDEX,
            );
        }
        if len == 0 || len > 16_384 {
            return None;
        }
        let u16_len = (len as usize).div_ceil(2);
        let mut buf = vec![0u16; u16_len];
        let mut actual_bytes = (buf.len() * 2) as u32;
        // SAFETY: `buf` holds `actual_bytes` writable bytes.
        let ok = unsafe {
            WinHttpQueryHeaders(
                req,
                query,
                WINHTTP_HEADER_NAME_BY_INDEX,
                buf.as_mut_ptr().cast::<c_void>(),
                &mut actual_bytes,
                WINHTTP_NO_HEADER_INDEX,
            )
        };
        if ok == 0 {
            return None;
        }
        let units = (actual_bytes as usize / 2).min(buf.len());
        let end = buf[..units].iter().position(|&c| c == 0).unwrap_or(units);
        Some(String::from_utf16_lossy(&buf[..end]))
    }

    fn query_status_code(req: HInternet) -> Result<u32, String> {
        let mut status: u32 = 0;
        let mut len = std::mem::size_of::<u32>() as u32;
        // SAFETY: `status` is a properly aligned 4-byte output buffer for `QUERY_FLAG_NUMBER`.
        let ok = unsafe {
            WinHttpQueryHeaders(
                req,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                WINHTTP_HEADER_NAME_BY_INDEX,
                (&mut status as *mut u32).cast::<c_void>(),
                &mut len,
                WINHTTP_NO_HEADER_INDEX,
            )
        };
        if ok == 0 {
            return Err(format!("WinHttpQueryHeaders(status) failed ({})", last_win32_error()));
        }
        Ok(status)
    }

    pub fn get_to_sink<S, P>(
        initial_url: &str,
        user_agent: &str,
        extra_headers: &str,
        allowed_hosts: &[&str],
        max_bytes: u64,
        mut on_chunk: S,
        mut on_progress: P,
    ) -> Result<(), String>
    where
        S: FnMut(&[u8], Option<u64>) -> Result<(), String>,
        P: FnMut(u64, Option<u64>),
    {
        let agent_w = wide_nul(user_agent);
        // SAFETY: Valid NUL-terminated UTF-16 user-agent string.
        let session_raw = unsafe {
            WinHttpOpen(
                agent_w.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                ptr::null(),
                ptr::null(),
                0,
            )
        };
        if session_raw.is_null() {
            return Err(format!("WinHttpOpen failed ({})", last_win32_error()));
        }
        let session = Handle(session_raw);

        // Bounded timeouts (ms): resolve=5s, connect=5s, send=10s, receive=30s.
        // SAFETY: `session.0` is a valid session handle.
        unsafe {
            let _ = WinHttpSetTimeouts(session.0, 5_000, 5_000, 10_000, 30_000);
            // Prefer TLS 1.2 + TLS 1.3; fall back to TLS 1.2 if older Windows rejects TLS 1.3 flag.
            let tls12_13 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3;
            let ok = WinHttpSetOption(
                session.0,
                WINHTTP_OPTION_SECURE_PROTOCOLS,
                (&tls12_13 as *const u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
            if ok == 0 {
                let tls12 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2;
                let ok12 = WinHttpSetOption(
                    session.0,
                    WINHTTP_OPTION_SECURE_PROTOCOLS,
                    (&tls12 as *const u32).cast::<c_void>(),
                    std::mem::size_of::<u32>() as u32,
                );
                if ok12 == 0 {
                    return Err(format!(
                        "failed enforcing TLS 1.2+ in WinHTTP ({})",
                        last_win32_error()
                    ));
                }
            }
        }

        let verb_w = wide_nul("GET");
        let headers_w = if extra_headers.is_empty() {
            None
        } else {
            Some(wide_nul(extra_headers))
        };

        let mut current_url = initial_url.to_owned();
        let mut send_extra_headers = true;

        for hop in 0..=MAX_REDIRECTS {
            let parsed = HttpsUrl::parse_and_validate(&current_url, allowed_hosts)?;
            let host_w = wide_nul(&parsed.host);
            let path_w = wide_nul(&parsed.path_and_query);

            // SAFETY: Valid session handle and NUL-terminated host string.
            let conn_raw = unsafe { WinHttpConnect(session.0, host_w.as_ptr(), parsed.port, 0) };
            if conn_raw.is_null() {
                return Err(format!("WinHttpConnect failed ({})", last_win32_error()));
            }
            let conn = Handle(conn_raw);

            // SAFETY: Valid connection handle and NUL-terminated verb/path strings.
            let req_raw = unsafe {
                WinHttpOpenRequest(
                    conn.0,
                    verb_w.as_ptr(),
                    path_w.as_ptr(),
                    ptr::null(),
                    ptr::null(),
                    ptr::null(),
                    WINHTTP_FLAG_SECURE,
                )
            };
            if req_raw.is_null() {
                return Err(format!("WinHttpOpenRequest failed ({})", last_win32_error()));
            }
            let req = Handle(req_raw);

            // Disable automatic redirects so every Location hop passes HTTPS + host allowlist checks.
            let disable_redirects = WINHTTP_DISABLE_REDIRECTS;
            // SAFETY: Valid request handle and 4-byte option buffer.
            let redir_ok = unsafe {
                WinHttpSetOption(
                    req.0,
                    WINHTTP_OPTION_DISABLE_FEATURE,
                    (&disable_redirects as *const u32).cast::<c_void>(),
                    std::mem::size_of::<u32>() as u32,
                )
            };
            if redir_ok == 0 {
                return Err(format!(
                    "failed disabling automatic redirects in WinHTTP ({})",
                    last_win32_error()
                ));
            }

            let (hdr_ptr, hdr_len) = match (&headers_w, send_extra_headers) {
                (Some(h), true) => (h.as_ptr(), (h.len() - 1) as u32),
                _ => (ptr::null(), 0),
            };
            // SAFETY: Valid request handle; optional headers buffer is valid UTF-16 of exact length.
            let sent = unsafe { WinHttpSendRequest(req.0, hdr_ptr, hdr_len, ptr::null(), 0, 0, 0) };
            if sent == 0 {
                return Err(format!("WinHttpSendRequest failed ({})", last_win32_error()));
            }
            // SAFETY: Valid request handle after successful send.
            let recvd = unsafe { WinHttpReceiveResponse(req.0, ptr::null_mut()) };
            if recvd == 0 {
                return Err(format!("WinHttpReceiveResponse failed ({})", last_win32_error()));
            }

            let status = query_status_code(req.0)?;
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_REDIRECTS {
                    return Err("too many HTTP redirects".to_owned());
                }
                let loc = query_header_string(req.0, WINHTTP_QUERY_LOCATION)
                    .ok_or_else(|| format!("redirect status {status} missing Location header"))?;
                // Drop API-specific headers when redirecting off the original API host.
                send_extra_headers = false;
                current_url = if loc.starts_with('/') && !loc.starts_with("//") {
                    if parsed.port == 443 {
                        format!("https://{}{loc}", parsed.host)
                    } else {
                        format!("https://{}:{}{loc}", parsed.host, parsed.port)
                    }
                } else if loc.starts_with("//") {
                    return Err("refusing protocol-relative redirect".to_owned());
                } else {
                    loc
                };
                continue;
            }
            if status != 200 {
                return Err(format!("HTTP {status} from {}", parsed.host));
            }

            let expected_len = query_header_string(req.0, WINHTTP_QUERY_CONTENT_LENGTH)
                .and_then(|s| s.trim().parse::<u64>().ok());
            if let Some(len) = expected_len
                && len > max_bytes
            {
                return Err(format!("response exceeds maximum allowed size ({len} > {max_bytes})"));
            }

            let mut buf = [0u8; 32_768];
            let mut total: u64 = 0;
            on_progress(0, expected_len);
            loop {
                let mut read: u32 = 0;
                // SAFETY: Valid request handle, writable 32 KiB buffer, valid output length pointer.
                let ok = unsafe {
                    WinHttpReadData(
                        req.0,
                        buf.as_mut_ptr().cast::<c_void>(),
                        buf.len() as u32,
                        &mut read,
                    )
                };
                if ok == 0 {
                    return Err(format!("WinHttpReadData failed ({})", last_win32_error()));
                }
                if read == 0 {
                    break;
                }
                let next_total = total.saturating_add(u64::from(read));
                if next_total > max_bytes {
                    return Err("response stream exceeded maximum allowed size".to_owned());
                }
                on_chunk(&buf[..read as usize], expected_len)?;
                total = next_total;
                on_progress(total, expected_len);
            }
            if let Some(expected) = expected_len
                && total != expected
            {
                return Err(format!(
                    "truncated HTTP response body ({total} != {expected} bytes)"
                ));
            }
            return Ok(());
        }

        Err("too many HTTP redirects".to_owned())
    }
}

#[cfg(target_os = "windows")]
use winhttp::get_to_sink;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_https_and_host_allowlist() {
        let ok = HttpsUrl::parse_and_validate(
            "https://api.github.com/repos/SymphonyVR/OVR-Notification-System/releases/latest",
            DEFAULT_ALLOWED_HOSTS,
        )
        .unwrap();
        assert_eq!(ok.host, "api.github.com");
        assert_eq!(ok.port, 443);

        assert!(HttpsUrl::parse_and_validate("http://api.github.com/a", DEFAULT_ALLOWED_HOSTS).is_err());
        assert!(HttpsUrl::parse_and_validate("https://evil.example.com/a.zip", DEFAULT_ALLOWED_HOSTS).is_err());
        assert!(HttpsUrl::parse_and_validate("https://user:pass@github.com/a", DEFAULT_ALLOWED_HOSTS).is_err());
        assert!(HttpsUrl::parse_and_validate("https://api.github.com/a\r\nX: y", DEFAULT_ALLOWED_HOSTS).is_err());
        assert!(HttpsUrl::parse_and_validate("https://api.github.com/a b", DEFAULT_ALLOWED_HOSTS).is_err());
    }
}
