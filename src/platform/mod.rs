#[cfg(target_os = "windows")]
pub mod windows;
pub mod wpn_images;

use std::collections::HashSet;
use std::fmt;

use crate::notification::{Notification, NotificationId, PermissionState};

/// Encoded image payload attached to an incoming notification event.
#[derive(Clone, PartialEq, Eq)]
pub struct NotificationImage {
    /// Encoded image bytes (PNG/JPEG/BMP/ICO), bounded to <= 4 MiB.
    pub bytes: Vec<u8>,
    /// Optional content-addressed cache key (`Some("img:<hash>")`) for a per-notification
    /// custom image (e.g. Discord PFP / sender avatar / inline image). `None` indicates a
    /// reusable application-wide logo keyed by sanitized `app_id`.
    pub custom_key: Option<String>,
    /// Whether the notification requested circular cropping (`hint-crop="circle"`).
    pub circle_crop: bool,
}

impl NotificationImage {
    pub fn app_logo(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            custom_key: None,
            circle_crop: false,
        }
    }

    pub fn custom(key: String, bytes: Vec<u8>, circle_crop: bool) -> Self {
        Self {
            bytes,
            custom_key: Some(key),
            circle_crop,
        }
    }
}

impl fmt::Debug for NotificationImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NotificationImage")
            .field("bytes", &self.bytes.len())
            .field("has_custom_key", &self.custom_key.is_some())
            .field("circle_crop", &self.circle_crop)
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

/// Diagnostics returned by the Phase 0 Windows listener probe.
#[derive(Debug, Clone)]
pub struct PlatformProbeReport {
    pub package_full_name: Option<String>,
    pub access_status: PermissionState,
    pub active_toast_count: usize,
    pub logo_samples: Vec<LogoProbeEntry>,
}
