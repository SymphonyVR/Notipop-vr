#[cfg(target_os = "windows")]
pub mod windows;

use std::collections::HashSet;
use std::fmt;

use crate::notification::{Notification, NotificationId, PermissionState};

/// Events pushed from the OS notification listener into the reactive application scheduler.
#[derive(Debug)]
pub enum PlatformEvent {
    NotificationArrived {
        notification: Notification,
        /// Optional encoded logo image bytes (PNG/BMP/etc.) fetched only on first sight of an app.
        icon_bytes: Option<Vec<u8>>,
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
