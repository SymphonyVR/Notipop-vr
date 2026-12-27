#[cfg(target_os = "windows")]
pub mod windows;
pub mod wpn_images;
#[cfg(target_os = "windows")]
pub mod wpn_listener;

use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use crate::config::ListenerBackendMode;
use crate::notification::{MAX_INFLIGHT_IMAGE_BYTES, Notification, NotificationId, PermissionState};

/// Process-wide in-flight image byte reservation enforcing the 32 MiB channel cap.
fn global_inflight_image_counter() -> &'static AtomicUsize {
    static COUNTER: OnceLock<AtomicUsize> = OnceLock::new();
    COUNTER.get_or_init(|| AtomicUsize::new(0))
}

#[derive(Debug)]
struct ImageBudgetPermit {
    counter: &'static AtomicUsize,
    bytes: usize,
}

impl Drop for ImageBudgetPermit {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// Try to reserve `len` bytes against `counter` (bounded by `cap`).
pub fn try_reserve_budget_bytes(counter: &AtomicUsize, len: usize, cap: usize) -> bool {
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        let Some(next) = cur.checked_add(len) else {
            return false;
        };
        if next > cap {
            return false;
        }
        match counter.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(observed) => cur = observed,
        }
    }
}

fn acquire_global_image_permit(len: usize) -> Option<Arc<ImageBudgetPermit>> {
    if len == 0 {
        return None;
    }
    let counter = global_inflight_image_counter();
    if !try_reserve_budget_bytes(counter, len, MAX_INFLIGHT_IMAGE_BYTES) {
        return None;
    }
    Some(Arc::new(ImageBudgetPermit {
        counter,
        bytes: len,
    }))
}

/// Alias for [`ListenerBackendMode`] used across platform listener APIs.
pub type ListenerBackendPreference = ListenerBackendMode;

/// Control commands sent from [`crate::app::NotificationApp`] to the active OS listener supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerCommand {
    /// Switch or re-evaluate the requested OS notification listener backend at runtime.
    SetBackendMode(ListenerBackendMode),
    /// Re-check backend availability and reconcile live notifications.
    Reconcile,
    /// Stop the listener supervisor cleanly.
    Shutdown,
}

/// Active OS notification listener backend actually running at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveListenerBackend {
    WinRt,
    WpnDb,
}

impl ActiveListenerBackend {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WinRt => "WinRT UserNotificationListener",
            Self::WpnDb => "Portable wpndatabase.db Watcher (no Developer Mode required)",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::WinRt => "WinRT",
            Self::WpnDb => "WpnDB",
        }
    }
}

/// Live availability and active-runtime state of OS notification backends, kept in sync
/// between the platform listener supervisor and the SteamVR Dashboard settings UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendStatus {
    /// Currently running backend (`None` if both backends are unavailable).
    pub active: Option<ActiveListenerBackend>,
    /// Whether WinRT `UserNotificationListener` is currently usable in this process
    /// (Package Identity present, Developer Mode active if dev-sparse package, access allowed).
    pub winrt_available: bool,
    /// Whether the portable `wpndatabase.db` watcher is currently usable.
    pub wpndb_available: bool,
}

impl Default for BackendStatus {
    fn default() -> Self {
        Self {
            active: None,
            winrt_available: false,
            wpndb_available: true,
        }
    }
}

impl BackendStatus {
    /// Resolve which concrete backend should run given a requested `mode` and live availability.
    pub const fn resolve_target(self, mode: ListenerBackendMode) -> Option<ActiveListenerBackend> {
        match mode {
            ListenerBackendMode::Auto => {
                if self.winrt_available {
                    Some(ActiveListenerBackend::WinRt)
                } else if self.wpndb_available {
                    Some(ActiveListenerBackend::WpnDb)
                } else {
                    None
                }
            }
            ListenerBackendMode::WinRt => {
                if self.winrt_available {
                    Some(ActiveListenerBackend::WinRt)
                } else if self.wpndb_available {
                    Some(ActiveListenerBackend::WpnDb)
                } else {
                    None
                }
            }
            ListenerBackendMode::WpnDb => {
                if self.wpndb_available {
                    Some(ActiveListenerBackend::WpnDb)
                } else if self.winrt_available {
                    Some(ActiveListenerBackend::WinRt)
                } else {
                    None
                }
            }
        }
    }

    /// True when the user explicitly selected a backend that is currently unavailable and the
    /// supervisor fell back to the other backend.
    pub const fn is_fallback_for(self, mode: ListenerBackendMode) -> bool {
        matches!(
            (mode, self.active),
            (ListenerBackendMode::WinRt, Some(ActiveListenerBackend::WpnDb))
                | (ListenerBackendMode::WpnDb, Some(ActiveListenerBackend::WinRt))
        )
    }
}

/// Encoded or owned straight-BGRA8 image payload attached to an incoming notification event.
#[derive(Clone)]
pub struct NotificationImage {
    /// Encoded image bytes (PNG/JPEG/BMP/ICO) when `raw_bgra_dimensions` is `None`, or tightly
    /// packed straight BGRA8 bytes (`w * h * 4`, `w, h <= MAX_DECODED_ICON_EDGE`) when
    /// `raw_bgra_dimensions` is `Some((w, h))`.
    pub bytes: Vec<u8>,
    /// Optional content-addressed cache key (`Some("img:<hash>")`) for a per-notification
    /// custom image (e.g. Discord PFP / sender avatar / inline image). `None` indicates a
    /// reusable application-wide logo keyed by sanitized `app_id`.
    pub custom_key: Option<String>,
    /// Whether the notification requested circular cropping (`hint-crop="circle"`).
    /// Applies only to encoded images (`raw_bgra_dimensions == None`); raw BGRA8 app logos use
    /// the standard concentric rounded-rect corner mask inside `AppIcon::from_bgra8_owned`.
    pub circle_crop: bool,
    /// Whether a custom image is an `appLogoOverride` (avatar/icon) vs a `hero`/`inline` body image
    /// (suppressed under `PrivacyMode::HideBody`).
    pub is_body_image: bool,
    /// `None` for encoded image blobs; `Some((width, height))` for pre-decoded straight BGRA8
    /// pixels (e.g. Win32 `IShellItemImageFactory` HBITMAP icons, zero PNG round-trip & zero swizzle).
    pub raw_bgra_dimensions: Option<(u32, u32)>,
    /// Shared RAII reservation against `MAX_INFLIGHT_IMAGE_BYTES` (32 MiB cap). Released when the
    /// last handle drops (whether processed, rejected on full channel, or closed on shutdown).
    permit: Option<Arc<ImageBudgetPermit>>,
}

impl PartialEq for NotificationImage {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
            && self.custom_key == other.custom_key
            && self.circle_crop == other.circle_crop
            && self.is_body_image == other.is_body_image
            && self.raw_bgra_dimensions == other.raw_bgra_dimensions
    }
}

impl Eq for NotificationImage {}

impl NotificationImage {
    pub fn app_logo(bytes: Vec<u8>) -> Self {
        let permit = acquire_global_image_permit(bytes.len());
        Self {
            bytes,
            custom_key: None,
            circle_crop: false,
            is_body_image: false,
            raw_bgra_dimensions: None,
            permit,
        }
    }

    pub fn app_logo_bgra8(width: u32, height: u32, bgra: Vec<u8>) -> Self {
        let permit = acquire_global_image_permit(bgra.len());
        Self {
            bytes: bgra,
            custom_key: None,
            circle_crop: false,
            is_body_image: false,
            raw_bgra_dimensions: Some((width, height)),
            permit,
        }
    }

    pub fn custom(key: String, bytes: Vec<u8>, circle_crop: bool) -> Self {
        Self::custom_with_placement(key, bytes, circle_crop, true)
    }

    pub fn custom_with_placement(
        key: String,
        bytes: Vec<u8>,
        circle_crop: bool,
        is_app_logo_override: bool,
    ) -> Self {
        let permit = acquire_global_image_permit(bytes.len());
        Self {
            bytes,
            custom_key: Some(key),
            circle_crop,
            is_body_image: !is_app_logo_override,
            raw_bgra_dimensions: None,
            permit,
        }
    }

    /// Returns `true` when this image holds an in-flight budget reservation (or is empty).
    pub fn within_inflight_budget(&self) -> bool {
        self.bytes.is_empty() || self.permit.is_some()
    }
}

impl fmt::Debug for NotificationImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NotificationImage")
            .field("bytes", &self.bytes.len())
            .field("has_custom_key", &self.custom_key.is_some())
            .field("circle_crop", &self.circle_crop)
            .field("raw_bgra_dimensions", &self.raw_bgra_dimensions)
            .finish()
    }
}

/// Events pushed from the OS notification listener into the reactive application scheduler.
#[derive(Debug)]
pub enum PlatformEvent {
    NotificationArrived {
        notification: Notification,
        /// Optional encoded image (per-notification custom image such as Discord PFP, or
        /// reusable app-wide logo fetched only when not yet cached).
        icon: Option<NotificationImage>,
    },
    NotificationRemoved(NotificationId),
    /// Snapshot of currently live OS notification IDs emitted on startup or reconnect.
    ReconciledLiveIds(HashSet<NotificationId>),
    PermissionChanged(PermissionState),
    /// Live listener backend availability or active-backend change (e.g., runtime switch from
    /// Dashboard Settings, or automatic fallback when Dev Mode / WinRT access is revoked).
    BackendStatusChanged(BackendStatus),
    /// Progress or completion signal emitted by the background GitHub Releases auto-updater.
    Update(crate::updater::UpdateEvent),
    /// Immediate process shutdown wakeup (e.g. from Win32 console Ctrl+C / Close handler).
    ShutdownRequested,
}

/// Platform notification listener error.
#[derive(Debug)]
pub enum PlatformError {
    MissingPackageIdentity,
    PermissionDenied,
    Unsupported(&'static str),
    Os(String),
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingPackageIdentity => write!(
                f,
                "Windows Package Identity is missing. Register the sparse MSIX package first \
                 using `packaging\\windows\\register-sparse-package.ps1`."
            ),
            Self::PermissionDenied => write!(
                f,
                "OS notification access was denied by the user or system policy."
            ),
            Self::Unsupported(msg) => write!(f, "unsupported platform capability: {msg}"),
            Self::Os(msg) => write!(f, "OS notification listener error: {msg}"),
        }
    }
}

impl std::error::Error for PlatformError {}

/// Privacy-safe logo diagnostic entry for one distinct app seen during `--probe-windows`.
#[derive(Debug, Clone)]
pub struct LogoProbeEntry {
    pub app_id: String,
    pub status: String,
}

/// Diagnostics returned by the Windows listener probe.
#[derive(Debug, Clone)]
pub struct PlatformProbeReport {
    pub backend: ActiveListenerBackend,
    pub developer_mode_enabled: bool,
    pub package_full_name: Option<String>,
    pub access_status: PermissionState,
    pub active_toast_count: usize,
    pub logo_samples: Vec<LogoProbeEntry>,
}
