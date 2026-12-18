use std::collections::HashSet;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Foundation::{Size, TypedEventHandler, Uri};
use windows::Management::Deployment::{PackageManager, RegisterPackageOptions};
use windows::Storage::Streams::{DataReader, IRandomAccessStreamWithContentType};
use windows::UI::Notifications::Management::{
    UserNotificationListener, UserNotificationListenerAccessStatus,
};
use windows::UI::Notifications::{
    KnownNotificationBindings, NotificationKinds, UserNotification,
    UserNotificationChangedEventArgs, UserNotificationChangedKind,
};
use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::{HSTRING, PWSTR};

use crate::notification::{AppIcon, Notification, NotificationId, PermissionState, sanitize_single_line};
use crate::platform::{
    LogoProbeEntry, NotificationImage, PlatformError, PlatformEvent, PlatformProbeReport,
    wpn_images,
};

/// Windows `DateTime.UniversalTime` epoch offset between 1601-01-01 and 1970-01-01 in 100ns ticks.
const WINDOWS_TO_UNIX_EPOCH_100NS: i64 = 116_444_736_000_000_000;
const SPARSE_PACKAGE_NAME: &str = "NexaVR.Notifications";
const SPARSE_PACKAGE_PUBLISHER: &str = "CN=NexaVRDev";
const EMBEDDED_APPX_MANIFEST: &str =
    include_str!("../../packaging/windows/AppxManifest.xml");

/// Query whether the running process currently holds Windows Package Identity
/// (via MSIX or sparse MSIX external-location registration).
pub fn current_package_full_name() -> Option<String> {
    let mut len: u32 = 0;
    // SAFETY: Calling with null buffer queries the required UTF-16 length per Win32 docs.
    let first = unsafe { GetCurrentPackageFullName(&mut len, None) };
    if first != ERROR_INSUFFICIENT_BUFFER || len == 0 {
        return None;
    }
    let mut buf = vec![0u16; len as usize];
    // SAFETY: `buf` has exact capacity `len` UTF-16 code units as reported by the first call.
    let status = unsafe { GetCurrentPackageFullName(&mut len, Some(PWSTR(buf.as_mut_ptr()))) };
    if status.is_err() {
        return None;
    }
    let trimmed_len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..trimmed_len]))
}

/// Automatically register a loose developer-mode sparse package pointing at the currently
/// running executable's directory so Windows grants Package Identity with zero certificates,
/// zero `makeappx`/`signtool` tools, and zero admin elevation.
///
/// Windows assigns Package Identity only at process creation time, so callers should re-launch
/// the current executable once after this succeeds.
pub fn register_sparse_identity_for_current_exe() -> Result<PathBuf, PlatformError> {
    let exe_path = std::env::current_exe()
        .map_err(|e| PlatformError::Os(format!("failed to locate current executable: {e}")))?;
    let exe_dir = exe_path.parent().ok_or_else(|| {
        PlatformError::Os("current executable has no parent directory".into())
    })?;
    let exe_name = exe_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| PlatformError::Os("invalid UTF-8 executable file name".into()))?;

    let stage_dir = identity_stage_dir()?;
    let assets_dir = stage_dir.join("Assets");
    std::fs::create_dir_all(&assets_dir)
        .map_err(|e| PlatformError::Os(format!("failed to create identity dir: {e}")))?;

    // Write minimal valid PNG icons required by AppxManifest.xml once.
    ensure_placeholder_png(&assets_dir.join("StoreLogo.png"), 50)?;
    ensure_placeholder_png(&assets_dir.join("Square44x44Logo.png"), 44)?;
    ensure_placeholder_png(&assets_dir.join("Square150x150Logo.png"), 150)?;

    // Patch Executable="..." if the binary was renamed while keeping Name/Publisher synced
    // with the embedded Win32 `.exe.manifest`.
    const EXEC_PLACEHOLDER: &str = "Executable=\"vr-notifications.exe\"";
    if !EMBEDDED_APPX_MANIFEST.contains(EXEC_PLACEHOLDER) {
        return Err(PlatformError::Os(
            "embedded AppxManifest.xml is missing Executable placeholder".into(),
        ));
    }
    let escaped_exe = xml_escape_attr(exe_name);
    let manifest_xml = EMBEDDED_APPX_MANIFEST.replace(
        EXEC_PLACEHOLDER,
        &format!("Executable=\"{escaped_exe}\""),
    );
    let manifest_path = stage_dir.join("AppxManifest.xml");
    std::fs::write(&manifest_path, manifest_xml)
        .map_err(|e| PlatformError::Os(format!("failed to write AppxManifest.xml: {e}")))?;

    let _com = ComApartmentGuard::init_mta()?;
    let pm = PackageManager::new().map_err(win_err)?;
    let options = RegisterPackageOptions::new().map_err(win_err)?;
    let ext_uri = path_to_file_uri(exe_dir)?;
    let manifest_uri = path_to_file_uri(&manifest_path)?;

    options.SetExternalLocationUri(&ext_uri).map_err(win_err)?;
    options.SetDeveloperMode(true).map_err(win_err)?;
    options
        .SetForceUpdateFromAnyVersion(true)
        .map_err(win_err)?;

    let op = pm
        .RegisterPackageByUriAsync(&manifest_uri, &options)
        .map_err(win_err)?;

    match op.join() {
        Ok(result) => {
            let ext_hr = result.ExtendedErrorCode().unwrap_or_default();
            if ext_hr.is_err() {
                let text = result
                    .ErrorText()
                    .map(|s| s.to_string_lossy())
                    .unwrap_or_default();
                return Err(format_deployment_error(ext_hr.0 as u32, &text));
            }
        }
        Err(join_err) => {
            let mut code = join_err.code().0 as u32;
            let mut text = join_err.to_string();
            if let Ok(result) = op.GetResults() {
                if let Ok(ext_hr) = result.ExtendedErrorCode()
                    && ext_hr.is_err()
                {
                    code = ext_hr.0 as u32;
                }
                if let Ok(err_text) = result.ErrorText() {
                    let s = err_text.to_string_lossy();
                    if !s.is_empty() {
                        text = s;
                    }
                }
            }
            return Err(format_deployment_error(code, &text));
        }
    }

    Ok(stage_dir)
}

/// Remove any registered `NexaVR.Notifications` sparse package for the current user.
pub fn unregister_sparse_identity() -> Result<bool, PlatformError> {
    let _com = ComApartmentGuard::init_mta()?;
    let pm = PackageManager::new().map_err(win_err)?;
    let packages = pm
        .FindPackagesByUserSecurityIdNamePublisher(
            &HSTRING::new(),
            &HSTRING::from(SPARSE_PACKAGE_NAME),
            &HSTRING::from(SPARSE_PACKAGE_PUBLISHER),
        )
        .map_err(win_err)?;

    let mut removed_any = false;
    for pkg in packages {
        let id = pkg.Id().map_err(win_err)?;
        let full_name = id.FullName().map_err(win_err)?;
        let op = pm.RemovePackageAsync(&full_name).map_err(win_err)?;
        match op.join() {
            Ok(result) => {
                let ext_hr = result.ExtendedErrorCode().unwrap_or_default();
                if ext_hr.is_err() {
                    let text = result
                        .ErrorText()
                        .map(|s| s.to_string_lossy())
                        .unwrap_or_default();
                    return Err(PlatformError::Os(format!(
                        "failed to unregister {} ({ext_hr:?}): {text}",
                        full_name.to_string_lossy()
                    )));
                }
                removed_any = true;
            }
            Err(join_err) => {
                let mut detail = join_err.to_string();
                if let Ok(result) = op.GetResults()
                    && let Ok(err_text) = result.ErrorText()
                {
                    let s = err_text.to_string_lossy();
                    if !s.is_empty() {
                        detail = s;
                    }
                }
                return Err(PlatformError::Os(format!(
                    "failed to unregister {}: {detail}",
                    full_name.to_string_lossy()
                )));
            }
        }
    }
    Ok(removed_any)
}

fn format_deployment_error(hr_code: u32, text: &str) -> PlatformError {
    // 0x80073CFF = ERROR_INSTALL_POLICY_FAILURE (Developer Mode disabled)
    if hr_code == 0x8007_3CFF {
        return PlatformError::Os(format!(
            "Windows Developer Mode is disabled, so automatic unsigned registration was blocked.\n\
             Enable Settings -> System -> For developers -> Developer Mode (one toggle), then re-run.\n\
             Details: {text}"
        ));
    }
    PlatformError::Os(format!(
        "automatic Windows Package Identity registration failed (0x{hr_code:08X}): {text}"
    ))
}

fn identity_stage_dir() -> Result<PathBuf, PlatformError> {
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    Ok(base.join("vr-notifications").join("identity"))
}

fn ensure_placeholder_png(path: &Path, size: u32) -> Result<(), PlatformError> {
    if path.exists() {
        return Ok(());
    }
    let mut img = image::RgbaImage::new(size, size);
    for (x, y, px) in img.enumerate_pixels_mut() {
        let border = x < 2 || y < 2 || x + 2 >= size || y + 2 >= size;
        *px = if border {
            image::Rgba([96, 165, 250, 255])
        } else {
            image::Rgba([24, 34, 52, 255])
        };
    }
    img.save(path)
        .map_err(|e| PlatformError::Os(format!("failed to write {}: {e}", path.display())))
}

fn xml_escape_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

fn encode_path_to_file_uri_str(path: &Path) -> Result<String, PlatformError> {
    let abs = std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .map_err(|e| PlatformError::Os(format!("failed to resolve absolute path: {e}")))?;
    let raw = abs
        .to_str()
        .ok_or_else(|| PlatformError::Os("path contains invalid UTF-8".into()))?;

    let (prefix, rest, is_drive_root) = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        ("file://", unc, false)
    } else if let Some(local) = raw.strip_prefix(r"\\?\") {
        ("file:///", local, true)
    } else if let Some(unc) = raw.strip_prefix(r"\\") {
        ("file://", unc, false)
    } else {
        ("file:///", raw, true)
    };

    let mut uri = String::with_capacity(prefix.len() + rest.len() + 16);
    uri.push_str(prefix);

    let bytes = rest.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\\' || b == b'/' {
            uri.push('/');
        } else if is_drive_root && idx == 1 && b == b':' && bytes[0].is_ascii_alphabetic() {
            uri.push(':');
        } else if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            uri.push(char::from(b));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            uri.push('%');
            uri.push(char::from(HEX[(b >> 4) as usize]));
            uri.push(char::from(HEX[(b & 0x0F) as usize]));
        }
    }
    Ok(uri)
}

fn path_to_file_uri(path: &Path) -> Result<Uri, PlatformError> {
    let uri = encode_path_to_file_uri_str(path)?;
    Uri::CreateUri(&HSTRING::from(uri)).map_err(win_err)
}

/// Phase 0 diagnostic probe: verify Package Identity, request notification access,
/// and enumerate active Windows toast notifications without starting a VR session.
pub fn probe_windows_notifications() -> Result<PlatformProbeReport, PlatformError> {
    let package_full_name = current_package_full_name();
    if package_full_name.is_none() {
        return Err(PlatformError::MissingPackageIdentity);
    }

    let _com = ComApartmentGuard::init_mta()?;
    let listener = UserNotificationListener::Current().map_err(win_err)?;
    let status = request_or_check_access(&listener)?;
    let (active_toast_count, logo_samples) = if status == PermissionState::Allowed {
        let list = listener
            .GetNotificationsAsync(NotificationKinds::Toast)
            .map_err(win_err)?
            .join()
            .map_err(win_err)?;
        let count = list.Size().map_err(win_err)? as usize;
        let mut seen = HashSet::new();
        let mut samples = Vec::new();
        for item in &list {
            if samples.len() >= 8 {
                break;
            }
            let app_info = match item.AppInfo() {
                Ok(a) => a,
                Err(_) => continue,
            };
            let app_id = sanitize_single_line(
                &app_info
                    .AppUserModelId()
                    .map(|s| s.to_string_lossy())
                    .unwrap_or_default(),
                256,
            );
            if !seen.insert(app_id.clone()) {
                continue;
            }
            let winrt_desc = match app_info.DisplayInfo() {
                Err(e) => format!("DisplayInfo err: {e}"),
                Ok(di) => probe_display_logo(&di),
            };
            let wpn_desc = match item.Id().ok().and_then(wpn_images::extract_custom_notification_image) {
                Some(extracted) => {
                    let dec = match AppIcon::decode_encoded_with_options(
                        &extracted.image.bytes,
                        crate::notification::MAX_DECODED_ICON_EDGE,
                        extracted.image.circle_crop,
                        1,
                    ) {
                        Some(ic) => format!("decoded {}x{} OK", ic.width, ic.height),
                        None => "decode FAILED".to_owned(),
                    };
                    format!(
                        "placement={}, circle={}, bytes={}, {dec}",
                        extracted.placement.as_str(),
                        extracted.image.circle_crop,
                        extracted.image.bytes.len()
                    )
                }
                None => "none".to_owned(),
            };
            samples.push(LogoProbeEntry {
                app_id,
                status: format!("winrt_logo=[{winrt_desc}] | wpn_custom=[{wpn_desc}]"),
            });
        }
        (count, samples)
    } else {
        (0, Vec::new())
    };

    Ok(PlatformProbeReport {
        package_full_name,
        access_status: status,
        active_toast_count,
        logo_samples,
    })
}

fn probe_display_logo(display_info: &windows::ApplicationModel::AppDisplayInfo) -> String {
    let stream_ref = match display_info.GetLogo(Size {
        Width: 192.0,
        Height: 192.0,
    }) {
        Ok(r) => r,
        Err(e) => return format!("GetLogo err: {e}"),
    };
    let stream = match stream_ref.OpenReadAsync().and_then(|op| op.join()) {
        Ok(s) => s,
        Err(e) => return format!("OpenReadAsync err: {e}"),
    };
    let content_type = sanitize_single_line(
        &stream
            .ContentType()
            .map(|s| s.to_string_lossy())
            .unwrap_or_else(|_| "<unknown>".to_owned()),
        128,
    );
    let size = stream.Size().unwrap_or(0);
    let bytes = match read_stream_bytes(&stream) {
        Some(b) => b,
        None => return format!("content_type={content_type}, size={size}, read failed"),
    };
    let magic: String = bytes
        .iter()
        .take(8)
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ");
    let decode = match AppIcon::decode_encoded(&bytes, 128, 1) {
        Some(ic) => format!("decoded {}x{} OK", ic.width, ic.height),
        None => "image::load_from_memory FAILED".to_owned(),
    };
    format!("content_type={content_type}, bytes={}, magic=[{magic}], {decode}", bytes.len())
}

/// Event-driven Windows WinRT `UserNotificationListener` running on a dedicated MTA thread.
///
/// Uses `COINIT_MULTITHREADED` so blocking waits (`recv_timeout` and WinRT `.join()`) cannot
/// deadlock an unpumped STA apartment. Subscribes to `NotificationChanged` rather than
/// continuously polling or enumerating all notifications.
pub struct WindowsNotificationListener {
    shutdown: Arc<AtomicBool>,
    wake_tx: mpsc::Sender<ListenerControl>,
    worker: Option<JoinHandle<()>>,
}

enum ListenerControl {
    Reconcile,
    Shutdown,
}

impl WindowsNotificationListener {
    /// Start the Windows notification listener and forward events into `event_tx`.
    ///
    /// `cached_icon_apps` is owned/updated by [`crate::app::NotificationApp`] so the listener
    /// skips redundant logo stream reads ONLY for apps whose icon is currently resident in
    /// `IconCache` (preventing stale skips after DND drops or LRU evictions).
    ///
    /// If `forward_existing_on_startup` is `true`, existing notifications currently in the
    /// Action Center are also emitted once on startup (useful for Phase 0 live verification).
    pub fn start(
        event_tx: mpsc::SyncSender<PlatformEvent>,
        cached_icon_apps: Arc<Mutex<HashSet<String>>>,
        forward_existing_on_startup: bool,
    ) -> Result<Self, PlatformError> {
        if current_package_full_name().is_none() {
            return Err(PlatformError::MissingPackageIdentity);
        }

        let shutdown = Arc::new(AtomicBool::new(false));
        let (wake_tx, wake_rx) = mpsc::channel::<ListenerControl>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), PlatformError>>();

        let shutdown_bg = Arc::clone(&shutdown);
        let worker = thread::Builder::new()
            .name("winrt-notif-listener".into())
            .spawn(move || {
                run_listener_thread(
                    event_tx,
                    cached_icon_apps,
                    wake_rx,
                    ready_tx,
                    shutdown_bg,
                    forward_existing_on_startup,
                );
            })
            .map_err(|e| PlatformError::Os(format!("failed to spawn WinRT listener thread: {e}")))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                shutdown,
                wake_tx,
                worker: Some(worker),
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                let _ = worker.join();
                Err(PlatformError::Os(
                    "WinRT listener thread exited before initialization completed".into(),
                ))
            }
        }
    }

    /// Trigger a manual state reconciliation (e.g. after runtime reconnect).
    pub fn request_reconcile(&self) {
        let _ = self.wake_tx.send(ListenerControl::Reconcile);
    }
}

impl Drop for WindowsNotificationListener {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.wake_tx.send(ListenerControl::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

struct ComApartmentGuard {
    initialized: bool,
    // `!Send + !Sync`: `CoUninitialize` must run on the exact thread that called `CoInitializeEx`.
    _not_send_sync: PhantomData<*const ()>,
}

impl ComApartmentGuard {
    fn init_mta() -> Result<Self, PlatformError> {
        // SAFETY: Standard Win32 COM MTA initialization for the calling thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                initialized: true,
                _not_send_sync: PhantomData,
            })
        } else {
            // RPC_E_CHANGED_MODE (0x80010106) means COM is already initialized on this thread;
            // we must not call CoUninitialize in that case.
            if hr.0 as u32 == 0x8001_0106 {
                Ok(Self {
                    initialized: false,
                    _not_send_sync: PhantomData,
                })
            } else {
                Err(PlatformError::Os(format!("CoInitializeEx failed: {hr:?}")))
            }
        }
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: Paired 1:1 with a successful `CoInitializeEx` on the same thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn run_listener_thread(
    event_tx: mpsc::SyncSender<PlatformEvent>,
    cached_icon_apps: Arc<Mutex<HashSet<String>>>,
    wake_rx: mpsc::Receiver<ListenerControl>,
    ready_tx: mpsc::Sender<Result<(), PlatformError>>,
    shutdown: Arc<AtomicBool>,
    forward_existing_on_startup: bool,
) {
    let _com = match ComApartmentGuard::init_mta() {
        Ok(guard) => guard,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    let listener = match UserNotificationListener::Current() {
        Ok(l) => l,
        Err(err) => {
            let _ = ready_tx.send(Err(win_err(err)));
            return;
        }
    };

    let initial_access = match request_or_check_access(&listener) {
        Ok(s) => s,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };
    let _ = event_tx.try_send(PlatformEvent::PermissionChanged(initial_access));
    if initial_access != PermissionState::Allowed {
        let _ = ready_tx.send(Err(PlatformError::PermissionDenied));
        return;
    }

    // Subscribe to `NotificationChanged` before initial reconciliation so no notification
    // arriving during startup is missed.
    let cb_listener = listener.clone();
    let cb_tx = event_tx.clone();
    let cb_logos = Arc::clone(&cached_icon_apps);
    let cb_shutdown = Arc::clone(&shutdown);

    let handler = TypedEventHandler::<UserNotificationListener, UserNotificationChangedEventArgs>::new(
        move |_sender, args| {
            if cb_shutdown.load(Ordering::Acquire) {
                return Ok(());
            }
            let Some(args) = args.as_ref() else {
                return Ok(());
            };
            let kind = args.ChangeKind()?;
            let raw_id = args.UserNotificationId()?;
            let id = NotificationId(u64::from(raw_id));

            match kind {
                UserNotificationChangedKind::Added => {
                    match cb_listener.GetNotification(raw_id) {
                        Ok(user_notif) => {
                            if let Some((notification, icon)) =
                                extract_notification(&user_notif, &cb_logos)
                            {
                                let _ = cb_tx.try_send(PlatformEvent::NotificationArrived {
                                    notification,
                                    icon,
                                });
                            }
                        }
                        Err(err) => {
                            if is_access_denied(&err) {
                                let _ = cb_tx.try_send(PlatformEvent::PermissionChanged(
                                    PermissionState::Denied,
                                ));
                            }
                        }
                    }
                }
                UserNotificationChangedKind::Removed => {
                    let _ = cb_tx.try_send(PlatformEvent::NotificationRemoved(id));
                }
                _ => {}
            }
            Ok(())
        },
    );

    let token = match listener.NotificationChanged(&handler) {
        Ok(tok) => tok,
        Err(err) => {
            let _ = ready_tx.send(Err(win_err(err)));
            return;
        }
    };

    // Signal successful startup to the caller.
    let _ = ready_tx.send(Ok(()));

    // One-time startup reconciliation.
    reconcile_now(
        &listener,
        &event_tx,
        &cached_icon_apps,
        forward_existing_on_startup,
    );

    let mut last_permission = initial_access;
    // Block on control channel with a bounded low-frequency permission-health check (5s).
    while !shutdown.load(Ordering::Acquire) {
        match wake_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(ListenerControl::Shutdown) => break,
            Ok(ListenerControl::Reconcile) => {
                reconcile_now(&listener, &event_tx, &cached_icon_apps, false);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(raw_status) = listener.GetAccessStatus() {
                    let mapped = map_access_status(raw_status);
                    if mapped != last_permission {
                        last_permission = mapped;
                        let _ = event_tx.try_send(PlatformEvent::PermissionChanged(mapped));
                        if mapped == PermissionState::Allowed {
                            reconcile_now(&listener, &event_tx, &cached_icon_apps, false);
                        }
                    }
                }
            }
        }
    }

    let _ = listener.RemoveNotificationChanged(token);
}

fn reconcile_now(
    listener: &UserNotificationListener,
    event_tx: &mpsc::SyncSender<PlatformEvent>,
    cached_icon_apps: &Arc<Mutex<HashSet<String>>>,
    forward_existing: bool,
) {
    let Ok(op) = listener.GetNotificationsAsync(NotificationKinds::Toast) else {
        return;
    };
    let Ok(list) = op.join() else {
        return;
    };
    let mut live_ids = HashSet::new();
    for item in &list {
        if let Ok(raw_id) = item.Id() {
            live_ids.insert(NotificationId(u64::from(raw_id)));
        }
        if forward_existing
            && let Some((notification, icon)) = extract_notification(&item, cached_icon_apps)
        {
            let _ = event_tx.try_send(PlatformEvent::NotificationArrived { notification, icon });
        }
    }
    let _ = event_tx.try_send(PlatformEvent::ReconciledLiveIds(live_ids));
}

fn request_or_check_access(
    listener: &UserNotificationListener,
) -> Result<PermissionState, PlatformError> {
    let current = map_access_status(listener.GetAccessStatus().map_err(win_err)?);
    if current == PermissionState::Allowed {
        return Ok(current);
    }
    let requested = listener
        .RequestAccessAsync()
        .map_err(win_err)?
        .join()
        .map_err(win_err)?;
    Ok(map_access_status(requested))
}

fn map_access_status(status: UserNotificationListenerAccessStatus) -> PermissionState {
    match status {
        UserNotificationListenerAccessStatus::Allowed => PermissionState::Allowed,
        UserNotificationListenerAccessStatus::Denied => PermissionState::Denied,
        UserNotificationListenerAccessStatus::Unspecified => PermissionState::Unknown,
        _ => PermissionState::Unsupported,
    }
}

fn extract_notification(
    user_notif: &UserNotification,
    cached_icon_apps: &Arc<Mutex<HashSet<String>>>,
) -> Option<(Notification, Option<NotificationImage>)> {
    let raw_id = user_notif.Id().ok()?;
    let id = NotificationId(u64::from(raw_id));

    let app_info = user_notif.AppInfo().ok();
    let app_id = app_info
        .as_ref()
        .and_then(|a| a.AppUserModelId().ok())
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    let display_info = app_info.as_ref().and_then(|a| a.DisplayInfo().ok());
    let app_name = display_info
        .as_ref()
        .and_then(|d| d.DisplayName().ok())
        .map(|s| s.to_string_lossy())
        .unwrap_or_else(|| app_id.clone());

    let (title, body) = extract_toast_text(user_notif);
    let created_at = user_notif
        .CreationTime()
        .ok()
        .map(|dt| windows_datetime_to_system_time(dt.universal_time))
        .unwrap_or_else(SystemTime::now);

    // Tier 1: Per-notification custom image from Windows `wpndatabase.db` toast XML
    // (e.g. Discord PFP `appLogoOverride`, VRCX avatar, hero/inline image).
    // Fetched immediately while short-lived app temp files are still present on disk.
    let icon = if let Some(extracted) = wpn_images::extract_custom_notification_image(raw_id) {
        Some(extracted.image)
    } else {
        // Tier 2: Reusable application logo via WinRT `AppDisplayInfo::GetLogo` (fetched only
        // when not already resident in `NotificationApp`'s `IconCache`).
        let normalized_app_id = sanitize_single_line(&app_id, 256);
        let already_cached = !normalized_app_id.is_empty()
            && cached_icon_apps
                .lock()
                .is_ok_and(|guard| guard.contains(&normalized_app_id));
        if !already_cached {
            display_info
                .as_ref()
                .and_then(read_app_logo_bytes)
                .map(NotificationImage::app_logo)
        } else {
            None
        }
    };

    Some((
        Notification {
            id,
            app_id,
            app_name,
            title,
            body,
            created_at,
            icon_key: None,
        },
        icon,
    ))
}

fn extract_toast_text(user_notif: &UserNotification) -> (String, String) {
    let Ok(notif) = user_notif.Notification() else {
        return (String::new(), String::new());
    };
    let Ok(visual) = notif.Visual() else {
        return (String::new(), String::new());
    };
    let Ok(toast_template) = KnownNotificationBindings::ToastGeneric() else {
        return (String::new(), String::new());
    };
    let Ok(binding) = visual.GetBinding(&toast_template) else {
        return (String::new(), String::new());
    };
    let Ok(elements) = binding.GetTextElements() else {
        return (String::new(), String::new());
    };

    let mut title = String::new();
    let mut body = String::new();
    for (idx, elem) in elements.into_iter().enumerate() {
        let Ok(text) = elem.Text() else { continue };
        let s = text.to_string_lossy();
        if s.trim().is_empty() {
            continue;
        }
        if idx == 0 && title.is_empty() {
            title = s;
        } else {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&s);
        }
    }
    (title, body)
}

fn read_app_logo_bytes(display_info: &windows::ApplicationModel::AppDisplayInfo) -> Option<Vec<u8>> {
    let stream_ref = display_info
        .GetLogo(Size {
            Width: 192.0,
            Height: 192.0,
        })
        .ok()?;
    let stream: IRandomAccessStreamWithContentType = stream_ref.OpenReadAsync().ok()?.join().ok()?;
    read_stream_bytes(&stream)
}

fn read_stream_bytes(stream: &IRandomAccessStreamWithContentType) -> Option<Vec<u8>> {
    let size = stream.Size().ok()?;
    // Guard against malformed/huge streams (cap at 2 MiB).
    if size == 0 || size > 2 * 1024 * 1024 {
        return None;
    }
    let reader = DataReader::CreateDataReader(stream).ok()?;
    let loaded = reader.LoadAsync(size as u32).ok()?.join().ok()?;
    if loaded == 0 {
        return None;
    }
    let mut buf = vec![0u8; loaded as usize];
    reader.ReadBytes(&mut buf).ok()?;
    Some(buf)
}

fn windows_datetime_to_system_time(universal_time_100ns: i64) -> SystemTime {
    let unix_100ns = universal_time_100ns.saturating_sub(WINDOWS_TO_UNIX_EPOCH_100NS);
    if unix_100ns <= 0 {
        return UNIX_EPOCH;
    }
    let secs = (unix_100ns / 10_000_000) as u64;
    let nanos = ((unix_100ns % 10_000_000) * 100) as u32;
    UNIX_EPOCH + Duration::new(secs, nanos)
}

fn is_access_denied(err: &windows::core::Error) -> bool {
    err.code().0 as u32 == 0x8007_0005 // E_ACCESSDENIED
}

fn win_err(err: windows::core::Error) -> PlatformError {
    if is_access_denied(&err) {
        PlatformError::PermissionDenied
    } else {
        PlatformError::Os(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_escape_attr_escapes_all_xml_metacharacters() {
        assert_eq!(
            xml_escape_attr("vr&<notify>\"'app.exe"),
            "vr&amp;&lt;notify&gt;&quot;&apos;app.exe"
        );
    }

    #[test]
    fn encode_path_to_file_uri_handles_special_chars_unicode_and_unc() {
        let special = encode_path_to_file_uri_str(Path::new(r"C:\dev\[vr] #1%?\日本語\app.exe"))
            .expect("encode drive path");
        assert_eq!(
            special,
            "file:///C:/dev/%5Bvr%5D%20%231%25%3F/%E6%97%A5%E6%9C%AC%E8%AA%9E/app.exe"
        );

        let unc = encode_path_to_file_uri_str(Path::new(r"\\server\share\vr dir\app.exe"))
            .expect("encode UNC path");
        assert_eq!(unc, "file://server/share/vr%20dir/app.exe");

        let extended_unc =
            encode_path_to_file_uri_str(Path::new(r"\\?\UNC\server\share\dir")).expect("UNC");
        assert_eq!(extended_unc, "file://server/share/dir");
    }
}
