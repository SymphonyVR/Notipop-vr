//! Zero-Developer-Mode portable Windows notification listener backed by Windows' local
//! `wpndatabase.db` (`System32\winsqlite3.dll`) + kernel-event overlapped `ReadDirectoryChangesW`.
//!
//! Architectural & safety invariants:
//! - Requires **zero** Windows Package Identity, **zero** MSIX registration, **zero** certificates,
//!   **zero** Developer Mode, and **zero** extra Cargo dependencies or features.
//! - Strictly event-driven: blocks inside `WaitForMultipleObjects([dir_event, shutdown_event])`
//!   at ~0.0% idle CPU, filtering `FILE_NOTIFY_INFORMATION` entries for `wpndatabase.db` /
//!   `wpndatabase.db-wal` (and retrying directory-watcher open with bounded backoff if it ever
//!   fails).
//! - Sound overlapped I/O lifecycle: `OVERLAPPED` and DWORD-aligned notify buffer are heap-owned
//!   via raw pointers (`Box::into_raw` / `Box::from_raw` in `Drop`), never pre-armed before moving
//!   by value, verified via `GetOverlappedResult(..., TRUE)` before reuse, and explicitly cancelled
//!   + drained via `CancelIoEx` + `GetOverlappedResult(..., TRUE)` before deallocation.
//! - Opens `wpndatabase.db` strictly read-only ONCE per wakeup (cached `CString` path), streams
//!   rows one at a time (`<= 256 KiB` peak XML), verifies `SQLITE_DONE` before reconciliation,
//!   and closes immediately so `WpnUserService` WAL checkpoints are never obstructed.
//! - Resolves localized app display names (bounded negative-caching LRU) and straight BGRA8 icons
//!   (`<= 192×192`, zero-copy into `AppIcon::from_bgra8_owned`) via Win32 `shell:AppsFolder`
//!   (`IShellItem` + `IShellItemImageFactory`) on the listener's STA thread.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CString, c_void};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::notification::{Notification, NotificationId, PermissionState, sanitize_single_line};
use crate::platform::{
    ActiveListenerBackend, LogoProbeEntry, NotificationImage, PlatformError, PlatformEvent,
    PlatformProbeReport, wpn_images,
};

/// Windows FILETIME epoch offset (1601-01-01 to 1970-01-01) in 100 ns ticks.
const WINDOWS_TO_UNIX_EPOCH_100NS: i64 = 116_444_736_000_000_000;
/// Bounded cache size for AUMID -> optional localized display name lookups (including negative hits).
const MAX_DISPLAY_NAME_CACHE: usize = 256;
/// Maximum recently emitted toast IDs tracked for removal reconciliation.
const MAX_TRACKED_EMITTED_IDS: usize = 64;
/// Batch size per SQLite streaming pass (looped when full to drain large bursts cleanly).
const TOAST_QUERY_BATCH_LIMIT: usize = 64;

/// Bounded FIFO/LRU-style display-name cache with negative-hit storage so unknown AUMIDs do not
/// re-invoke `shell:AppsFolder` COM lookups on every toast.
struct DisplayNameCache {
    map: HashMap<String, Option<String>>,
    order: VecDeque<String>,
}

impl DisplayNameCache {
    fn new() -> Self {
        Self {
            map: HashMap::with_capacity(64),
            order: VecDeque::with_capacity(64),
        }
    }

    fn get(&self, key: &str) -> Option<&Option<String>> {
        self.map.get(key)
    }

    fn insert(&mut self, key: String, val: Option<String>) {
        if let Some(slot) = self.map.get_mut(&key) {
            *slot = val;
            return;
        }
        if self.map.len() >= MAX_DISPLAY_NAME_CACHE
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, val);
    }
}

/// Portable zero-Dev-Mode Windows notification listener using overlapped `ReadDirectoryChangesW`
/// on `%LOCALAPPDATA%\Microsoft\Windows\Notifications\` and read-only `winsqlite3.dll` queries.
pub struct WpnDbNotificationListener {
    shutdown: Arc<AtomicBool>,
    shutdown_event: EventHandle,
    worker: Option<JoinHandle<()>>,
}

impl WpnDbNotificationListener {
    pub fn start(
        event_tx: mpsc::SyncSender<PlatformEvent>,
        cached_icon_apps: Arc<Mutex<HashSet<String>>>,
        forward_existing_on_startup: bool,
    ) -> Result<Self, PlatformError> {
        let notif_dir = wpn_images::wpndatabase_dir().ok_or_else(|| {
            PlatformError::Os(
                "Windows Notifications directory (%LOCALAPPDATA%\\Microsoft\\Windows\\Notifications) not found"
                    .into(),
            )
        })?;
        let db_path_cstr = wpn_images::wpndatabase_path_cstr().ok_or_else(|| {
            PlatformError::Os(
                "Windows wpndatabase.db not found under %LOCALAPPDATA%\\Microsoft\\Windows\\Notifications"
                    .into(),
            )
        })?;
        // Verify read-only SQLite access synchronously before spawning the background thread.
        let initial_max_id = wpn_images::WpnDbSession::open_cached(&db_path_cstr, 100)
            .and_then(|s| s.query_max_toast_id())
            .ok_or_else(|| {
                PlatformError::Os(
                    "failed to open Windows wpndatabase.db read-only via System32\\winsqlite3.dll"
                        .into(),
                )
            })?;

        let shutdown_event = EventHandle::new_manual_reset()?;
        let worker_shutdown_event = shutdown_event.duplicate_for_thread()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_bg = Arc::clone(&shutdown);

        let worker = thread::Builder::new()
            .name("wpndb-notif-listener".into())
            .spawn(move || {
                run_wpndb_listener_thread(
                    notif_dir,
                    db_path_cstr,
                    initial_max_id,
                    event_tx,
                    cached_icon_apps,
                    worker_shutdown_event,
                    shutdown_bg,
                    forward_existing_on_startup,
                );
            })
            .map_err(|e| PlatformError::Os(format!("failed to spawn WpnDb listener thread: {e}")))?;

        Ok(Self {
            shutdown,
            shutdown_event,
            worker: Some(worker),
        })
    }
}

impl Drop for WpnDbNotificationListener {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.shutdown_event.signal();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Probe `wpndatabase.db` and `shell:AppsFolder` icon resolution without requiring Package Identity.
pub fn probe_wpndb_notifications(
    developer_mode_enabled: bool,
    package_full_name: Option<String>,
) -> Result<PlatformProbeReport, PlatformError> {
    let _com = StaComGuard::init();
    let session = wpn_images::WpnDbSession::open(100).ok_or_else(|| {
        PlatformError::Os(
            "failed to query Windows wpndatabase.db via System32\\winsqlite3.dll".into(),
        )
    })?;
    let mut live_ids = HashSet::new();
    if !session.query_live_toast_ids_into(&mut live_ids) {
        return Err(PlatformError::Os(
            "failed to enumerate live toasts from wpndatabase.db".into(),
        ));
    }

    let mut seen = HashSet::new();
    let mut logo_samples = Vec::new();
    let _ = session.for_each_recent_toast(64, |row| {
        if logo_samples.len() >= 8 {
            return false;
        }
        let app_id = sanitize_single_line(&row.app_id, 256);
        if app_id.is_empty() || !seen.insert(app_id.clone()) {
            return true;
        }
        let custom_desc = match wpn_images::extract_custom_image_from_xml(&row.payload_xml) {
            Some(extracted) => format!(
                "placement={}, circle={}, bytes={}",
                extracted.placement.as_str(),
                extracted.image.circle_crop,
                extracted.image.bytes.len()
            ),
            None => "none".to_owned(),
        };
        let shell_desc = match shell_apps::resolve_app_display_and_icon(&row.app_id, true) {
            Some(app) => {
                let clean_name = sanitize_single_line(&app.display_name, 128);
                match app.icon_bgra {
                    Some(ic) => format!("name={clean_name:?}, shell_icon={}x{} OK", ic.width, ic.height),
                    None => format!("name={clean_name:?}, shell_icon=none"),
                }
            }
            None => "shell_icon=unavailable".to_owned(),
        };
        logo_samples.push(LogoProbeEntry {
            app_id,
            status: format!("wpndb_shell=[{shell_desc}] | wpn_custom=[{custom_desc}]"),
        });
        logo_samples.len() < 8
    });

    Ok(PlatformProbeReport {
        backend: ActiveListenerBackend::WpnDb,
        developer_mode_enabled,
        package_full_name,
        access_status: PermissionState::Allowed,
        active_toast_count: live_ids.len(),
        logo_samples,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_wpndb_listener_thread(
    notif_dir: std::path::PathBuf,
    mut db_path_cstr: CString,
    initial_max_id: u32,
    event_tx: mpsc::SyncSender<PlatformEvent>,
    cached_icon_apps: Arc<Mutex<HashSet<String>>>,
    shutdown_event: EventHandle,
    shutdown: Arc<AtomicBool>,
    forward_existing_on_startup: bool,
) {
    // STA apartment supports Win32 `SHCreateItemInKnownFolder(FOLDERID_AppsFolder)` icon handlers.
    let _com = StaComGuard::init();
    let _ = event_tx.try_send(PlatformEvent::PermissionChanged(PermissionState::Allowed));

    let mut display_names = DisplayNameCache::new();
    let mut tracked_emitted: VecDeque<u32> = VecDeque::with_capacity(MAX_TRACKED_EMITTED_IDS);
    let mut live_ids_scratch: HashSet<u32> = HashSet::with_capacity(128);
    let mut last_seen_id = initial_max_id;

    if forward_existing_on_startup {
        let mut recent = Vec::new();
        if let Some(session) = wpn_images::WpnDbSession::open_cached(&db_path_cstr, 100) {
            let _ = session.for_each_recent_toast(16, |row| {
                recent.push(row);
                true
            });
        }
        recent.reverse(); // oldest -> newest
        for row in recent {
            last_seen_id = last_seen_id.max(row.id);
            emit_toast_row(
                row,
                &event_tx,
                &cached_icon_apps,
                &mut display_names,
                &mut tracked_emitted,
            );
        }
    }

    let mut watch_state = ArmedDirWatcher::open(&notif_dir).ok();
    let mut reopen_backoff_ms: u32 = 2_000;

    // Arm watcher in place (after move) and immediately drain any toasts that arrived between
    // `start()`'s watermark query and watcher arming so zero startup notifications are missed.
    if let Some(armed) = watch_state.as_mut()
        && !armed.rearm()
    {
        watch_state = None;
    }
    if !forward_existing_on_startup && !shutdown.load(Ordering::Acquire) {
        poll_and_emit_changes(
            &mut db_path_cstr,
            &mut last_seen_id,
            &shutdown,
            &event_tx,
            &cached_icon_apps,
            &mut display_names,
            &mut tracked_emitted,
            &mut live_ids_scratch,
        );
    }

    while !shutdown.load(Ordering::Acquire) {
        let should_poll = match watch_state.as_mut() {
            Some(armed) => match armed.wait_for_change_or_shutdown(&shutdown_event) {
                WaitOutcome::Changed => true,
                WaitOutcome::UnrelatedFile => false,
                WaitOutcome::Shutdown => break,
                WaitOutcome::Failed => {
                    // Drop failed watcher cleanly and fall back to bounded reopen backoff (no busy-spin).
                    watch_state = None;
                    false
                }
            },
            None => {
                if shutdown_event.wait_ms(reopen_backoff_ms) {
                    break;
                }
                if let Ok(mut reopened) = ArmedDirWatcher::open(&notif_dir)
                    && reopened.rearm()
                {
                    watch_state = Some(reopened);
                    reopen_backoff_ms = 2_000;
                } else {
                    reopen_backoff_ms = reopen_backoff_ms.saturating_mul(2).min(5_000);
                }
                true
            }
        };

        if shutdown.load(Ordering::Acquire) {
            break;
        }
        if !should_poll {
            continue;
        }

        // Coalesce burst WAL page writes briefly (25 ms) while staying instantly cancellable on shutdown.
        if shutdown_event.wait_ms(25) || shutdown.load(Ordering::Acquire) {
            break;
        }

        // Re-arm directory watcher BEFORE reading SQLite so any toast arriving during our query
        // triggers another wakeup cleanly without missing an event.
        if let Some(armed) = watch_state.as_mut()
            && !armed.rearm()
        {
            watch_state = None;
        }

        poll_and_emit_changes(
            &mut db_path_cstr,
            &mut last_seen_id,
            &shutdown,
            &event_tx,
            &cached_icon_apps,
            &mut display_names,
            &mut tracked_emitted,
            &mut live_ids_scratch,
        );
    }

    // Explicit drop cancels any pending overlapped ReadDirectoryChangesW and drains it safely.
    drop(watch_state);
}

#[allow(clippy::too_many_arguments)]
fn poll_and_emit_changes(
    db_path_cstr: &mut CString,
    last_seen_id: &mut u32,
    shutdown: &AtomicBool,
    event_tx: &mpsc::SyncSender<PlatformEvent>,
    cached_icon_apps: &Arc<Mutex<HashSet<String>>>,
    display_names: &mut DisplayNameCache,
    tracked_emitted: &mut VecDeque<u32>,
    live_ids_scratch: &mut HashSet<u32>,
) {
    // Open ONE short-lived read-only SQLite session per wakeup (re-resolving path on error) and
    // close it immediately at function exit so `WpnUserService` WAL checkpointing is never blocked.
    let session = match wpn_images::WpnDbSession::open_cached(db_path_cstr, 100) {
        Some(s) => s,
        None => {
            if let Some(refreshed) = wpn_images::wpndatabase_path_cstr() {
                *db_path_cstr = refreshed;
                match wpn_images::WpnDbSession::open_cached(db_path_cstr, 100) {
                    Some(s) => s,
                    None => return,
                }
            } else {
                return;
            }
        }
    };

    // Handle DB recreation / ID counter reset gracefully.
    if let Some(current_max) = session.query_max_toast_id()
        && current_max < *last_seen_id
    {
        *last_seen_id = current_max;
    }

    // Stream new toasts one row at a time (`<= 256 KiB` live XML peak) and drain bursts > 64.
    // Strictly guaranteed to terminate even on skipped/oversized rows or immediate shutdown.
    drain_batches(last_seen_id, TOAST_QUERY_BATCH_LIMIT, shutdown, |after_id, limit| {
        session.for_each_new_toast_since(after_id, limit, |row| {
            if shutdown.load(Ordering::Acquire) {
                return false;
            }
            emit_toast_row(row, event_tx, cached_icon_apps, display_names, tracked_emitted);
            true
        })
    });

    if shutdown.load(Ordering::Acquire) {
        return;
    }

    // Reconcile removals for recently emitted live notifications ONLY when `SQLITE_DONE` succeeded.
    if !tracked_emitted.is_empty() && session.query_live_toast_ids_into(live_ids_scratch) {
        tracked_emitted.retain(|&id| {
            if live_ids_scratch.contains(&id) {
                true
            } else {
                let _ = event_tx.try_send(PlatformEvent::NotificationRemoved(NotificationId(
                    u64::from(id),
                )));
                false
            }
        });
    }
}

/// Strictly terminating burst-drain cursor loop: advances `*last_seen_id` using each batch's
/// `max_id_seen` (including skipped oversized rows) and stops immediately if shutdown is signaled,
/// a batch is partial, or the watermark fails to strictly advance.
fn drain_batches(
    last_seen_id: &mut u32,
    batch_limit: usize,
    shutdown: &AtomicBool,
    mut fetch_batch: impl FnMut(u32, usize) -> Option<wpn_images::StreamBatchSummary>,
) {
    while !shutdown.load(Ordering::Acquire) {
        let Some(summary) = fetch_batch(*last_seen_id, batch_limit) else {
            break;
        };
        if summary.max_id_seen <= *last_seen_id {
            break;
        }
        *last_seen_id = summary.max_id_seen;
        if summary.rows_scanned < batch_limit {
            break;
        }
    }
}

fn is_usable_handler_display_name(raw: &str) -> bool {
    let t = raw.trim();
    !t.is_empty() && !t.starts_with("ms-resource:") && !t.starts_with("@{")
}

fn emit_toast_row(
    row: wpn_images::WpnToastRow,
    event_tx: &mpsc::SyncSender<PlatformEvent>,
    cached_icon_apps: &Arc<Mutex<HashSet<String>>>,
    display_names: &mut DisplayNameCache,
    tracked_emitted: &mut VecDeque<u32>,
) {
    let (title, body) = wpn_images::parse_toast_text(&row.payload_xml);
    if title.is_empty() && body.is_empty() {
        return;
    }

    // Tier 1: Per-notification custom image from the already-loaded toast XML (zero extra DB open).
    let custom_icon = wpn_images::extract_custom_image_from_xml(&row.payload_xml).map(|e| e.image);
    // Drop `payload_xml` eagerly before any Shell icon extraction or channel send.
    drop(row.payload_xml);

    let normalized_app_id = sanitize_single_line(&row.app_id, 256);
    let already_cached = !normalized_app_id.is_empty()
        && cached_icon_apps
            .lock()
            .is_ok_and(|guard| guard.contains(&normalized_app_id));

    let need_shell_icon = custom_icon.is_none() && !already_cached && !row.app_id.is_empty();

    let handler_name = row
        .display_name
        .filter(|s| is_usable_handler_display_name(s))
        .map(|s| sanitize_single_line(&s, 128));
    let cached_name_entry = if handler_name.is_none() {
        display_names.get(&normalized_app_id).cloned()
    } else {
        None
    };
    let need_shell_name =
        handler_name.is_none() && cached_name_entry.is_none() && !row.app_id.is_empty();

    let mut resolved_name = handler_name.or_else(|| cached_name_entry.flatten());
    let mut shell_icon = None;

    if need_shell_icon || need_shell_name {
        match shell_apps::resolve_app_display_and_icon(&row.app_id, need_shell_icon) {
            Some(app) => {
                if need_shell_name {
                    let clean = sanitize_single_line(&app.display_name, 128);
                    let stored = (!clean.is_empty()).then_some(clean);
                    display_names.insert(normalized_app_id, stored.clone());
                    resolved_name = stored;
                }
                if let Some(ic) = app.icon_bgra {
                    shell_icon = Some(NotificationImage::app_logo_bgra8(ic.width, ic.height, ic.bgra));
                }
            }
            None if need_shell_name => {
                // Negative cache prevents repeated COM misses for raw/system AUMIDs.
                display_names.insert(normalized_app_id, None);
            }
            None => {}
        }
    }

    let app_name = resolved_name.unwrap_or_else(|| friendly_app_name_from_aumid(&row.app_id));
    let created_at = windows_filetime_to_system_time(row.arrival_time_100ns);
    let icon = custom_icon
        .or(shell_icon)
        .filter(NotificationImage::within_inflight_budget);

    if tracked_emitted.len() >= MAX_TRACKED_EMITTED_IDS {
        tracked_emitted.pop_front();
    }
    tracked_emitted.push_back(row.id);

    let _ = event_tx.try_send(PlatformEvent::NotificationArrived {
        notification: Notification {
            id: NotificationId(u64::from(row.id)),
            app_id: row.app_id,
            app_name,
            title,
            body,
            created_at,
            icon_key: None,
        },
        icon,
    });
}

/// Derive a clean human-readable app name when neither `HandlerAssets.DisplayName` nor
/// `shell:AppsFolder` provides a localized display name.
pub fn friendly_app_name_from_aumid(aumid: &str) -> String {
    let trimmed = aumid.trim();
    if trimmed.is_empty() {
        return "Notification".to_owned();
    }
    // File path AUMID (e.g. `C:\Program Files\App\MyApp.exe` or `{GUID}\App\MyApp.exe`).
    if (trimmed.contains('\\') || trimmed.contains('/'))
        && let Some(stem) = Path::new(trimmed).file_stem().and_then(|s| s.to_str())
        && !stem.trim().is_empty()
    {
        return stem.trim().to_owned();
    }
    // Packaged UWP/MSIX AUMID (`Publisher.AppName_hash!AppId`): strip `_hash` ONLY when `!` is present.
    let base = if let Some((family, _app_id)) = trimmed.split_once('!') {
        family.split('_').next().unwrap_or(family)
    } else {
        trimmed
    };
    if base.starts_with("Windows.SystemToast.") {
        return "Windows".to_owned();
    }
    // Reverse-DNS / dotted AUMID (e.g. `com.squirrel.Discord.Discord` -> `Discord`).
    if let Some(last) = base.rsplit('.').find(|seg| !seg.trim().is_empty()) {
        return last.trim().to_owned();
    }
    trimmed.to_owned()
}

fn windows_filetime_to_system_time(filetime_100ns: i64) -> SystemTime {
    let unix_100ns = filetime_100ns.saturating_sub(WINDOWS_TO_UNIX_EPOCH_100NS);
    if unix_100ns <= 0 {
        return UNIX_EPOCH;
    }
    let secs = (unix_100ns / 10_000_000) as u64;
    let nanos = ((unix_100ns % 10_000_000) * 100) as u32;
    UNIX_EPOCH + Duration::new(secs, nanos)
}

// ============================================================================
// Win32 STA COM guard
// ============================================================================

struct StaComGuard {
    initialized: bool,
    _not_send_sync: std::marker::PhantomData<*const ()>,
}

impl StaComGuard {
    fn init() -> Self {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        // SAFETY: Standard Win32 COM STA init for the calling thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self {
            initialized: hr.is_ok(),
            _not_send_sync: std::marker::PhantomData,
        }
    }
}

impl Drop for StaComGuard {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: Paired 1:1 with successful `CoInitializeEx` on the same thread.
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

// ============================================================================
// Sound Win32 Overlapped ReadDirectoryChangesW + Event Handles
// ============================================================================

mod win32_watch {
    use std::ffi::c_void;

    pub const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;
    pub const FILE_LIST_DIRECTORY: u32 = 0x0001;
    pub const FILE_SHARE_READ: u32 = 0x0001;
    pub const FILE_SHARE_WRITE: u32 = 0x0002;
    pub const FILE_SHARE_DELETE: u32 = 0x0004;
    pub const OPEN_EXISTING: u32 = 3;
    pub const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    pub const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    pub const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x0000_0001;
    pub const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x0000_0008;
    pub const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x0000_0010;
    pub const DUPLICATE_SAME_ACCESS: u32 = 0x0000_0002;
    pub const ERROR_IO_PENDING: u32 = 997;
    pub const WAIT_OBJECT_0: u32 = 0x0000_0000;
    pub const WAIT_OBJECT_1: u32 = 0x0000_0001;
    pub const INFINITE: u32 = 0xFFFF_FFFF;

    #[repr(C)]
    pub struct Overlapped {
        pub internal: usize,
        pub internal_high: usize,
        pub offset: u32,
        pub offset_high: u32,
        pub h_event: *mut c_void,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        pub fn CreateEventW(
            lp_event_attributes: *const c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> *mut c_void;
        pub fn SetEvent(h_event: *mut c_void) -> i32;
        pub fn ResetEvent(h_event: *mut c_void) -> i32;
        pub fn DuplicateHandle(
            h_source_process: *mut c_void,
            h_source_handle: *mut c_void,
            h_target_process: *mut c_void,
            lp_target_handle: *mut *mut c_void,
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_options: u32,
        ) -> i32;
        pub fn GetCurrentProcess() -> *mut c_void;
        pub fn ReadDirectoryChangesW(
            h_directory: *mut c_void,
            lp_buffer: *mut c_void,
            n_buffer_length: u32,
            b_watch_subtree: i32,
            dw_notify_filter: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut Overlapped,
            lp_completion_routine: *const c_void,
        ) -> i32;
        pub fn CancelIoEx(h_file: *mut c_void, lp_overlapped: *mut Overlapped) -> i32;
        pub fn GetOverlappedResult(
            h_file: *mut c_void,
            lp_overlapped: *mut Overlapped,
            lp_number_of_bytes_transferred: *mut u32,
            b_wait: i32,
        ) -> i32;
        pub fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
        pub fn WaitForMultipleObjects(
            n_count: u32,
            lp_handles: *const *mut c_void,
            b_wait_all: i32,
            dw_milliseconds: u32,
        ) -> u32;
        pub fn CloseHandle(h_object: *mut c_void) -> i32;
        pub fn GetLastError() -> u32;
    }
}

struct EventHandle(*mut c_void);

// SAFETY: Win32 kernel event handles are thread-safe to signal/wait across threads; each
// `EventHandle` owns its own distinct handle (via `DuplicateHandle`) and closes it once on Drop.
unsafe impl Send for EventHandle {}

impl EventHandle {
    fn new_manual_reset() -> Result<Self, PlatformError> {
        // SAFETY: Valid null security attributes/name for unnamed manual-reset Win32 event.
        let h = unsafe { win32_watch::CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if h.is_null() {
            return Err(PlatformError::Os("CreateEventW failed".into()));
        }
        Ok(Self(h))
    }

    fn duplicate_for_thread(&self) -> Result<Self, PlatformError> {
        let mut dup: *mut c_void = ptr::null_mut();
        // SAFETY: `self.0` is an open Win32 event handle in the current process.
        let ok = unsafe {
            let proc = win32_watch::GetCurrentProcess();
            win32_watch::DuplicateHandle(
                proc,
                self.0,
                proc,
                &mut dup,
                0,
                0,
                win32_watch::DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 || dup.is_null() {
            return Err(PlatformError::Os("DuplicateHandle(event) failed".into()));
        }
        Ok(Self(dup))
    }

    fn signal(&self) {
        // SAFETY: `self.0` is a valid Win32 event handle.
        unsafe {
            let _ = win32_watch::SetEvent(self.0);
        }
    }

    fn reset(&self) {
        // SAFETY: `self.0` is a valid Win32 event handle.
        unsafe {
            let _ = win32_watch::ResetEvent(self.0);
        }
    }

    fn wait_ms(&self, ms: u32) -> bool {
        // SAFETY: `self.0` is a valid Win32 event handle.
        unsafe { win32_watch::WaitForSingleObject(self.0, ms) == win32_watch::WAIT_OBJECT_0 }
    }
}

impl Drop for EventHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Owned handle closed once.
            unsafe {
                let _ = win32_watch::CloseHandle(self.0);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitOutcome {
    Changed,
    UnrelatedFile,
    Shutdown,
    Failed,
}

/// Inspect a `ReadDirectoryChangesW` `FILE_NOTIFY_INFORMATION` byte buffer and return `true` if
/// `wpndatabase.db` or `wpndatabase.db-wal` changed (or if `transferred == 0`, indicating kernel
/// buffer overflow where changes must conservatively be polled).
fn notify_buffer_mentions_wpndb(buf_bytes: &[u8], transferred: usize) -> bool {
    if transferred == 0 {
        return true;
    }
    let limit = transferred.min(buf_bytes.len());
    let mut offset = 0usize;
    while offset + 12 <= limit {
        let next_off = u32::from_le_bytes([
            buf_bytes[offset],
            buf_bytes[offset + 1],
            buf_bytes[offset + 2],
            buf_bytes[offset + 3],
        ]) as usize;
        let name_byte_len = u32::from_le_bytes([
            buf_bytes[offset + 8],
            buf_bytes[offset + 9],
            buf_bytes[offset + 10],
            buf_bytes[offset + 11],
        ]) as usize;
        let name_start = offset + 12;
        if name_byte_len >= 2 && name_byte_len <= limit - name_start && (name_byte_len & 1) == 0 {
            let u16_count = name_byte_len / 2;
            let mut is_wpndb = false;
            if u16_count == 14 || u16_count == 18 {
                let target: &[u8] = if u16_count == 14 {
                    b"wpndatabase.db"
                } else {
                    b"wpndatabase.db-wal"
                };
                is_wpndb = (0..u16_count).all(|idx| {
                    let b0 = buf_bytes[name_start + idx * 2];
                    let b1 = buf_bytes[name_start + idx * 2 + 1];
                    b1 == 0 && b0.to_ascii_lowercase() == target[idx]
                });
            }
            if is_wpndb {
                return true;
            }
        }
        if next_off == 0 || next_off > limit - offset {
            break;
        }
        offset += next_off;
    }
    false
}

struct ArmedDirWatcher {
    dir_handle: *mut c_void,
    dir_event: EventHandle,
    /// Raw heap pointers (`Box::into_raw`) so kernel overlapped I/O never aliases a moving `Box`
    /// (`Unique`/`noalias`) across struct moves. Freed in `Drop` ONLY after `CancelIoEx` + drain.
    overlapped: *mut win32_watch::Overlapped,
    buf: *mut [u32; 1024],
    pending: bool,
}

impl ArmedDirWatcher {
    /// Open directory handle and allocate overlapped I/O buffers WITHOUT arming yet (so moving
    /// the returned `Self` into its worker-loop slot never moves an active overlapped handle).
    fn open(dir: &Path) -> Result<Self, PlatformError> {
        let mut wide: Vec<u16> = dir
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .collect();
        wide.push(0);

        // SAFETY: Valid NUL-terminated UTF-16 directory path opened for overlapped change notifications.
        let handle = unsafe {
            win32_watch::CreateFileW(
                wide.as_ptr(),
                win32_watch::FILE_LIST_DIRECTORY,
                win32_watch::FILE_SHARE_READ
                    | win32_watch::FILE_SHARE_WRITE
                    | win32_watch::FILE_SHARE_DELETE,
                ptr::null(),
                win32_watch::OPEN_EXISTING,
                win32_watch::FILE_FLAG_BACKUP_SEMANTICS | win32_watch::FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if handle.is_null() || handle == win32_watch::INVALID_HANDLE_VALUE {
            return Err(PlatformError::Os(
                "CreateFileW(Notifications dir) failed".into(),
            ));
        }
        let dir_event = match EventHandle::new_manual_reset() {
            Ok(ev) => ev,
            Err(err) => {
                unsafe {
                    let _ = win32_watch::CloseHandle(handle);
                }
                return Err(err);
            }
        };

        let overlapped = Box::into_raw(Box::new(win32_watch::Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: ptr::null_mut(),
        }));
        let buf = Box::into_raw(Box::new([0u32; 1024]));

        Ok(Self {
            dir_handle: handle,
            dir_event,
            overlapped,
            buf,
            pending: false,
        })
    }

    fn rearm(&mut self) -> bool {
        if self.pending {
            return true;
        }
        self.dir_event.reset();
        // SAFETY: `self.pending == false`, so no kernel I/O currently accesses `self.overlapped`.
        unsafe {
            (*self.overlapped).internal = 0;
            (*self.overlapped).internal_high = 0;
            (*self.overlapped).offset = 0;
            (*self.overlapped).offset_high = 0;
            (*self.overlapped).h_event = self.dir_event.0;
        }

        let filter = win32_watch::FILE_NOTIFY_CHANGE_LAST_WRITE
            | win32_watch::FILE_NOTIFY_CHANGE_SIZE
            | win32_watch::FILE_NOTIFY_CHANGE_FILE_NAME;
        let mut bytes: u32 = 0;
        // SAFETY: `self.buf` (4 KiB DWORD-aligned) and `self.overlapped` live at stable heap
        // addresses via raw pointers and are explicitly cancelled & drained in `Drop`.
        let ok = unsafe {
            win32_watch::ReadDirectoryChangesW(
                self.dir_handle,
                self.buf.cast::<c_void>(),
                (1024 * std::mem::size_of::<u32>()) as u32,
                0,
                filter,
                &mut bytes,
                self.overlapped,
                ptr::null(),
            )
        };
        if ok != 0 {
            self.pending = true;
            return true;
        }
        let err = unsafe { win32_watch::GetLastError() };
        if err == win32_watch::ERROR_IO_PENDING {
            self.pending = true;
            return true;
        }
        self.pending = false;
        false
    }

    fn wait_for_change_or_shutdown(&mut self, shutdown_event: &EventHandle) -> WaitOutcome {
        if !self.pending && !self.rearm() {
            return WaitOutcome::Failed;
        }
        let handles = [self.dir_event.0, shutdown_event.0];
        // SAFETY: Both event handles are valid; blocks in kernel with 0% idle CPU.
        let wait = unsafe {
            win32_watch::WaitForMultipleObjects(2, handles.as_ptr(), 0, win32_watch::INFINITE)
        };
        match wait {
            win32_watch::WAIT_OBJECT_0 => {
                let mut transferred: u32 = 0;
                // SAFETY: `b_wait = 1` guarantees overlapped I/O has fully completed before we
                // clear `self.pending` or read `self.buf`.
                let ok = unsafe {
                    win32_watch::GetOverlappedResult(
                        self.dir_handle,
                        self.overlapped,
                        &mut transferred,
                        1,
                    )
                };
                self.pending = false;
                if ok == 0 {
                    return WaitOutcome::Failed;
                }
                // SAFETY: `self.pending == false` and `GetOverlappedResult` succeeded, so the
                // kernel is done writing to `self.buf`.
                let buf_bytes = unsafe {
                    std::slice::from_raw_parts(
                        self.buf.cast::<u8>(),
                        1024 * std::mem::size_of::<u32>(),
                    )
                };
                if notify_buffer_mentions_wpndb(buf_bytes, transferred as usize) {
                    WaitOutcome::Changed
                } else {
                    // Re-arm immediately when ignoring an unrelated file touch.
                    if self.rearm() {
                        WaitOutcome::UnrelatedFile
                    } else {
                        WaitOutcome::Failed
                    }
                }
            }
            win32_watch::WAIT_OBJECT_1 => WaitOutcome::Shutdown,
            _ => WaitOutcome::Failed,
        }
    }
}

impl Drop for ArmedDirWatcher {
    fn drop(&mut self) {
        if self.pending {
            // SAFETY: Cancel pending kernel overlapped I/O and block via `GetOverlappedResult(..., TRUE)`
            // until the OS finishes touching `self.overlapped` and `self.buf` before freeing them.
            unsafe {
                let _ = win32_watch::CancelIoEx(self.dir_handle, self.overlapped);
                let mut transferred: u32 = 0;
                let _ = win32_watch::GetOverlappedResult(
                    self.dir_handle,
                    self.overlapped,
                    &mut transferred,
                    1,
                );
            }
            self.pending = false;
        }
        if !self.dir_handle.is_null() && self.dir_handle != win32_watch::INVALID_HANDLE_VALUE {
            // SAFETY: Owned directory handle closed once after overlapped I/O is fully drained.
            unsafe {
                let _ = win32_watch::CloseHandle(self.dir_handle);
            }
        }
        // SAFETY: Kernel I/O is completely drained; reclaim heap allocations from `Box::into_raw`.
        unsafe {
            drop(Box::from_raw(self.overlapped));
            drop(Box::from_raw(self.buf));
        }
    }
}

// ============================================================================
// Zero-Package-Identity App Display Name & Icon Extraction (`shell:AppsFolder`)
// ============================================================================

mod shell_apps {
    use std::ffi::c_void;
    use std::ptr;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // FOLDERID_AppsFolder: {1E87508D-89C2-42F0-8A7E-645A0F50CA58}
    const FOLDERID_APPS_FOLDER: Guid = Guid {
        data1: 0x1E87_508D,
        data2: 0x89C2,
        data3: 0x42F0,
        data4: [0x8A, 0x7E, 0x64, 0x5A, 0x0F, 0x50, 0xCA, 0x58],
    };
    // IID_IShellItem: {43826D1E-E718-42EE-BC55-A1E261C37BFE}
    const IID_ISHELL_ITEM: Guid = Guid {
        data1: 0x4382_6D1E,
        data2: 0xE718,
        data3: 0x42EE,
        data4: [0xBC, 0x55, 0xA1, 0xE2, 0x61, 0xC3, 0x7B, 0xFE],
    };
    // IID_IShellItemImageFactory: {BCC18B79-BA16-442F-80C4-8A59C30C463B}
    const IID_ISHELL_ITEM_IMAGE_FACTORY: Guid = Guid {
        data1: 0xBCC1_8B79,
        data2: 0xBA16,
        data3: 0x442F,
        data4: [0x80, 0xC4, 0x8A, 0x59, 0xC3, 0x0C, 0x46, 0x3B],
    };

    const SIGDN_NORMALDISPLAY: u32 = 0x0000_0000;
    const SIIGBF_BIGGERSIZEOK: i32 = 0x01;
    const SIIGBF_ICONONLY: i32 = 0x04;
    const BI_RGB: u32 = 0;
    const DIB_RGB_COLORS: u32 = 0;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Size {
        cx: i32,
        cy: i32,
    }

    #[repr(C)]
    struct Bitmap {
        bm_type: i32,
        bm_width: i32,
        bm_height: i32,
        bm_width_bytes: i32,
        bm_planes: u16,
        bm_bits_pixel: u16,
        bm_bits: *mut c_void,
    }

    #[repr(C)]
    struct BitmapInfoHeader {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_x_pels_per_meter: i32,
        bi_y_pels_per_meter: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHCreateItemInKnownFolder(
            kfid: *const Guid,
            dw_kf_flags: u32,
            psz_item: *const u16,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> i32;
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(pv: *mut c_void);
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn GetObjectW(h: *mut c_void, c: i32, pv: *mut c_void) -> i32;
        fn GetDIBits(
            hdc: *mut c_void,
            hbm: *mut c_void,
            start: u32,
            c_lines: u32,
            lpv_bits: *mut c_void,
            lpbmi: *mut BitmapInfoHeader,
            usage: u32,
        ) -> i32;
        fn DeleteObject(ho: *mut c_void) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetDC(hwnd: *mut c_void) -> *mut c_void;
        fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
    }

    struct ComPtr(*mut c_void);

    impl ComPtr {
        unsafe fn vtable_entry(&self, index: usize) -> *const c_void {
            // SAFETY: Valid COM object whose first word points to its vtable array.
            let vtbl = unsafe { *(self.0 as *const *const *const c_void) };
            unsafe { *vtbl.add(index) }
        }

        fn query_interface(&self, riid: &Guid) -> Option<ComPtr> {
            type FnQi = unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32;
            let mut out: *mut c_void = ptr::null_mut();
            // SAFETY: `IUnknown::QueryInterface` is vtable slot 0 on every COM interface.
            let hr = unsafe {
                let qi: FnQi = std::mem::transmute(self.vtable_entry(0));
                qi(self.0, riid, &mut out)
            };
            if hr >= 0 && !out.is_null() {
                Some(ComPtr(out))
            } else {
                None
            }
        }
    }

    impl Drop for ComPtr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                type FnRelease = unsafe extern "system" fn(*mut c_void) -> u32;
                // SAFETY: `IUnknown::Release` is vtable slot 2 on every COM interface.
                unsafe {
                    let rel: FnRelease = std::mem::transmute(self.vtable_entry(2));
                    rel(self.0);
                }
            }
        }
    }

    struct HBitmapGuard(*mut c_void);
    impl Drop for HBitmapGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = DeleteObject(self.0);
                }
            }
        }
    }

    struct ScreenDcGuard(*mut c_void);
    impl Drop for ScreenDcGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = ReleaseDC(ptr::null_mut(), self.0);
                }
            }
        }
    }

    struct CoTaskMemStr(*mut u16);
    impl Drop for CoTaskMemStr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CoTaskMemFree(self.0.cast::<c_void>());
                }
            }
        }
    }

    pub struct RawBgraIcon {
        pub width: u32,
        pub height: u32,
        pub bgra: Vec<u8>,
    }

    pub struct ResolvedShellApp {
        pub display_name: String,
        pub icon_bgra: Option<RawBgraIcon>,
    }

    /// Resolve localized display name and optional `<= 192×192` straight BGRA8 icon for `aumid`
    /// via Windows `shell:AppsFolder` (works for Win32 & UWP apps with zero Package Identity).
    pub fn resolve_app_display_and_icon(
        aumid: &str,
        fetch_icon: bool,
    ) -> Option<ResolvedShellApp> {
        let trimmed = aumid.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut wide: Vec<u16> = trimmed.encode_utf16().collect();
        wide.push(0);

        let mut item_ptr: *mut c_void = ptr::null_mut();
        // SAFETY: Valid GUIDs and NUL-terminated UTF-16 AUMID.
        let hr = unsafe {
            SHCreateItemInKnownFolder(
                &FOLDERID_APPS_FOLDER,
                0,
                wide.as_ptr(),
                &IID_ISHELL_ITEM,
                &mut item_ptr,
            )
        };
        if hr < 0 || item_ptr.is_null() {
            return None;
        }
        let item = ComPtr(item_ptr);

        // `IShellItem::GetDisplayName` is vtable slot 5 (IUnknown 0..2, BindToHandler 3, GetParent 4, GetDisplayName 5).
        let display_name = {
            type FnGetDisplayName =
                unsafe extern "system" fn(*mut c_void, u32, *mut *mut u16) -> i32;
            let mut raw_name: *mut u16 = ptr::null_mut();
            let hr_name = unsafe {
                let f: FnGetDisplayName = std::mem::transmute(item.vtable_entry(5));
                f(item.0, SIGDN_NORMALDISPLAY, &mut raw_name)
            };
            if hr_name >= 0 && !raw_name.is_null() {
                let _guard = CoTaskMemStr(raw_name);
                // SAFETY: `GetDisplayName` succeeded and returned a NUL-terminated UTF-16 string
                // owned until `CoTaskMemFree`.
                let mut len = 0usize;
                while len < 256 && unsafe { *raw_name.add(len) } != 0 {
                    len += 1;
                }
                let slice = unsafe { std::slice::from_raw_parts(raw_name, len) };
                String::from_utf16_lossy(slice)
            } else {
                String::new()
            }
        };

        let icon_bgra = if fetch_icon {
            item.query_interface(&IID_ISHELL_ITEM_IMAGE_FACTORY)
                .and_then(|factory| extract_factory_icon_bgra8(&factory))
        } else {
            None
        };

        Some(ResolvedShellApp {
            display_name,
            icon_bgra,
        })
    }

    fn extract_factory_icon_bgra8(factory: &ComPtr) -> Option<RawBgraIcon> {
        // `IShellItemImageFactory::GetImage` is vtable slot 3 (after IUnknown 0..2).
        type FnGetImage =
            unsafe extern "system" fn(*mut c_void, Size, i32, *mut *mut c_void) -> i32;
        let mut hbm_raw: *mut c_void = ptr::null_mut();
        let hr = unsafe {
            let f: FnGetImage = std::mem::transmute(factory.vtable_entry(3));
            f(
                factory.0,
                Size { cx: 192, cy: 192 },
                SIIGBF_BIGGERSIZEOK | SIIGBF_ICONONLY,
                &mut hbm_raw,
            )
        };
        if hr < 0 || hbm_raw.is_null() {
            return None;
        }
        let hbm = HBitmapGuard(hbm_raw);

        let mut bmp: Bitmap = unsafe { std::mem::zeroed() };
        let got = unsafe {
            GetObjectW(
                hbm.0,
                std::mem::size_of::<Bitmap>() as i32,
                (&mut bmp as *mut Bitmap).cast::<c_void>(),
            )
        };
        if got <= 0 || bmp.bm_width <= 0 || bmp.bm_height <= 0 {
            return None;
        }
        let w = bmp.bm_width as u32;
        let h = bmp.bm_height as u32;
        if w > 512 || h > 512 {
            return None;
        }
        let byte_len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;

        let dc_raw = unsafe { GetDC(ptr::null_mut()) };
        if dc_raw.is_null() {
            return None;
        }
        let dc = ScreenDcGuard(dc_raw);

        let mut bmi = BitmapInfoHeader {
            bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
            bi_width: w as i32,
            bi_height: -(h as i32), // Top-down 32bpp BGRA DIB
            bi_planes: 1,
            bi_bit_count: 32,
            bi_compression: BI_RGB,
            bi_size_image: 0,
            bi_x_pels_per_meter: 0,
            bi_y_pels_per_meter: 0,
            bi_clr_used: 0,
            bi_clr_important: 0,
        };
        let mut pixels = vec![0u8; byte_len];
        let lines = unsafe {
            GetDIBits(
                dc.0,
                hbm.0,
                0,
                h,
                pixels.as_mut_ptr().cast::<c_void>(),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        };
        if lines != h as i32 {
            return None;
        }

        // Normalize alpha in-place directly in BGRA8 (zero RGB<->BGR round-trip when square <= 192):
        // - Legacy 24-bit icons have all-zero alpha with non-zero RGB -> force opaque alpha = 255.
        // - Standard Windows Shell 32bpp DIBs are premultiplied BGRA (PARGB) -> un-premultiply when
        //   valid premultiplied invariants hold across the bitmap.
        let mut any_alpha_nonzero = false;
        let mut any_rgb_nonzero = false;
        let mut looks_premultiplied = true;
        for px in pixels.as_chunks::<4>().0 {
            let [b, g, r, a] = *px;
            if a != 0 {
                any_alpha_nonzero = true;
            }
            if r != 0 || g != 0 || b != 0 {
                any_rgb_nonzero = true;
            }
            if r > a || g > a || b > a {
                looks_premultiplied = false;
            }
        }

        if !any_alpha_nonzero && any_rgb_nonzero {
            for px in pixels.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
        } else if looks_premultiplied {
            for px in pixels.as_chunks_mut::<4>().0 {
                let [b, g, r, a] = *px;
                if a > 0 && a < 255 {
                    let a16 = u16::from(a);
                    px[0] = ((u16::from(b) * 255 + a16 / 2) / a16).min(255) as u8;
                    px[1] = ((u16::from(g) * 255 + a16 / 2) / a16).min(255) as u8;
                    px[2] = ((u16::from(r) * 255 + a16 / 2) / a16).min(255) as u8;
                }
            }
        }

        // Fast path: square icon <= 192×192 (the common case for `GetImage(192, 192)`) stays
        // owned BGRA8 directly with zero extra allocation and zero channel swizzle!
        let max_edge = crate::notification::MAX_DECODED_ICON_EDGE;
        if w == h && w <= max_edge {
            return Some(RawBgraIcon {
                width: w,
                height: h,
                bgra: pixels,
            });
        }

        // Rare fallback for non-square or >192px HBITMAPs: center-crop/downscale cleanly.
        for px in pixels.as_chunks_mut::<4>().0 {
            px.swap(0, 2); // BGRA -> RGBA for `image` resize
        }
        let img = image::RgbaImage::from_raw(w, h, pixels)?;
        let target = w.min(h).min(max_edge);
        let resized = image::DynamicImage::ImageRgba8(img).resize_to_fill(
            target,
            target,
            image::imageops::FilterType::Triangle,
        );
        let out = resized.into_rgba8();
        let (ow, oh) = (out.width(), out.height());
        let mut bgra = out.into_raw();
        for px in bgra.as_chunks_mut::<4>().0 {
            px.swap(0, 2); // RGBA -> BGRA in place
        }
        Some(RawBgraIcon {
            width: ow,
            height: oh,
            bgra,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friendly_app_name_parses_desktop_uwp_system_underscores_and_paths() {
        assert_eq!(friendly_app_name_from_aumid("com.squirrel.Discord.Discord"), "Discord");
        assert_eq!(
            friendly_app_name_from_aumid("Microsoft.WindowsStore_8wekyb3d8bbwe!App"),
            "WindowsStore"
        );
        assert_eq!(friendly_app_name_from_aumid("My_App.Desktop_Client"), "Desktop_Client");
        assert_eq!(friendly_app_name_from_aumid("Windows.SystemToast.LowDisk"), "Windows");
        assert_eq!(
            friendly_app_name_from_aumid(r"C:\Program Files\Valve\Steam\steam.exe"),
            "steam"
        );
        assert_eq!(friendly_app_name_from_aumid(""), "Notification");
    }

    #[test]
    fn notify_buffer_filters_wpndb_files_and_handles_overflow() {
        fn build_entry(name: &str, next_off: u32) -> Vec<u8> {
            let utf16: Vec<u16> = name.encode_utf16().collect();
            let name_bytes = (utf16.len() * 2) as u32;
            let mut v = Vec::new();
            v.extend_from_slice(&next_off.to_le_bytes());
            v.extend_from_slice(&3u32.to_le_bytes()); // FILE_ACTION_MODIFIED
            v.extend_from_slice(&name_bytes.to_le_bytes());
            for u in utf16 {
                v.extend_from_slice(&u.to_le_bytes());
            }
            while v.len() % 4 != 0 {
                v.push(0);
            }
            v
        }

        // Overflow (transferred == 0) must conservatively return true.
        assert!(notify_buffer_mentions_wpndb(&[], 0));

        // Unrelated file change (`wpndatabase.db-shm`) must be ignored.
        let shm = build_entry("wpndatabase.db-shm", 0);
        assert!(!notify_buffer_mentions_wpndb(&shm, shm.len()));

        // Chained entries: unrelated first, then `wpndatabase.db-wal` (case-insensitive) -> true.
        let mut first = build_entry("other.tmp", 0);
        let first_len = first.len() as u32;
        first[0..4].copy_from_slice(&first_len.to_le_bytes());
        let second = build_entry("WpnDatabase.db-WAL", 0);
        first.extend_from_slice(&second);
        assert!(notify_buffer_mentions_wpndb(&first, first.len()));
    }

    #[test]
    fn usable_handler_display_name_filters_indirect_windows_resources() {
        assert!(!is_usable_handler_display_name(""));
        assert!(!is_usable_handler_display_name("ms-resource:AppDisplayName"));
        assert!(!is_usable_handler_display_name("@{Pkg_1.0?ms-resource://Pkg/Name}"));
        assert!(is_usable_handler_display_name("Discord"));
    }

    #[test]
    fn drain_batches_terminates_on_skipped_full_batch_shutdown_and_large_bursts() {
        let shutdown = AtomicBool::new(false);

        // 1. Full batch of 64 skipped rows with non-advancing ID must terminate in 1 iteration (no spin).
        let mut cursor = 100u32;
        let mut calls = 0usize;
        drain_batches(&mut cursor, 64, &shutdown, |_after, _lim| {
            calls += 1;
            Some(wpn_images::StreamBatchSummary {
                rows_scanned: 64,
                max_id_seen: 0, // e.g. invalid raw_id rows
            })
        });
        assert_eq!(calls, 1);
        assert_eq!(cursor, 100);

        // 2. Multi-batch burst (64 oversized/valid + 10 tail) drains cleanly in 2 calls.
        let mut cursor = 100u32;
        let mut calls = 0usize;
        drain_batches(&mut cursor, 64, &shutdown, |after, _lim| {
            calls += 1;
            if after == 100 {
                Some(wpn_images::StreamBatchSummary {
                    rows_scanned: 64,
                    max_id_seen: 164,
                })
            } else {
                Some(wpn_images::StreamBatchSummary {
                    rows_scanned: 10,
                    max_id_seen: 174,
                })
            }
        });
        assert_eq!(calls, 2);
        assert_eq!(cursor, 174);

        // 3. Shutdown signaled mid-burst stops immediately without fetching a second batch.
        let mut cursor = 100u32;
        let mut calls = 0usize;
        drain_batches(&mut cursor, 64, &shutdown, |_after, _lim| {
            calls += 1;
            shutdown.store(true, Ordering::Release);
            Some(wpn_images::StreamBatchSummary {
                rows_scanned: 64,
                max_id_seen: 164,
            })
        });
        assert_eq!(calls, 1);
        assert_eq!(cursor, 164);
    }
}
