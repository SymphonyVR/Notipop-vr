//! Platform-neutral pre-captured surface attachment.
//!
//! This module is the single sanctioned unsafe_code escape hatch inside
//! nexa-render-core: OS window handles are raw machine words by nature.
//! Every unsafe item carries its SAFETY justification inline.
#![allow(unsafe_code)]

use std::any::Any;
use std::sync::Arc;

use raw_window_handle::{
    DisplayHandle, HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
    WindowHandle,
};

/// Platform-neutral pre-captured surface attachment.
///
/// winit only guarantees handle acquisition on the event-loop thread, while
/// engine renderer bring-up/recovery happens on worker threads. Capturing the
/// raw handles once and moving *them* across threads sidesteps that ordering
/// constraint for every platform winit supports, not just Win32.
///
/// This is a NON-OWNING attachment: the `Arc<Window>` dual payload remains
/// the lifetime anchor, and `keep_alive` lets the producer deposit an opaque
/// lease that travels with the binding for any producer whose handle validity
/// is tied to a secondary resource.
///
/// Windows payload sufficiency (recorded for future platform arms): rwh 0.6's
/// `RawDisplayHandle::Windows` is an empty marker — HINSTANCE was removed
/// from the raw ABI — and wgpu-hal's dx12 `create_surface` only asserts the
/// Windows display variant while consuming solely the HWND from
/// `RawWindowHandle::Win32`. The captured pair therefore reproduces the same
/// surface-creation inputs the superseded Win32 handle did. X11/Wayland/
/// AndroidNdk display handles are NOT empty markers: they carry live
/// connection pointers that cannot be defaulted or captured empty, so those
/// arms must capture a real display handle on the loop thread before this
/// binding can stand in for the window off-thread.
#[derive(Clone)]
pub struct SurfaceBinding {
    window: RawWindowHandle,
    display: RawDisplayHandle,
    keep_alive: Option<Arc<dyn Any + Send + Sync>>,
}

// SAFETY: raw_window_handle 0.6 raw enums are plain captured machine-word
// values (handles/integers); storing or moving them performs no dereference,
// so moving a SurfaceBinding between threads cannot create aliasing or data
// races from the raw side. `keep_alive` is Send+Sync by its trait bound.
// Actual OS-window liveness is guaranteed by the caller's keep-alive anchor,
// exactly as with the previous RawWin32Handle. Per-platform additions must
// extend this justification (Wayland/X11/Android carry explicit lifetime
// caveats and are not yet added).
unsafe impl Send for SurfaceBinding {}
// SAFETY: sharing &SurfaceBinding exposes read-only access to plain
// machine-word handle values plus a Send+Sync lease; with no interior
// mutability, concurrent shared reads from many threads cannot race.
// Per-platform additions must extend this justification (see Send above).
unsafe impl Sync for SurfaceBinding {}

impl SurfaceBinding {
    /// Build a binding from already-captured raw handles, with no extra lease.
    pub fn from_raw(window: RawWindowHandle, display: RawDisplayHandle) -> Self {
        Self {
            window,
            display,
            keep_alive: None,
        }
    }

    /// Attach an opaque keep-alive lease to this binding.
    pub fn with_lease(mut self, lease: Arc<dyn Any + Send + Sync>) -> Self {
        self.keep_alive = Some(lease);
        self
    }

    /// Capture the window/display handles from any winit-compatible source.
    pub fn capture<W: HasWindowHandle + HasDisplayHandle + ?Sized>(window: &W) -> Option<Self> {
        let raw_window = window.window_handle().ok()?.as_raw();
        let raw_display = window.display_handle().ok()?.as_raw();
        Some(Self::from_raw(raw_window, raw_display))
    }

    /// Capture handle payloads and attach an opaque keep-alive lease in one call.
    pub fn capture_with_lease<W: HasWindowHandle + HasDisplayHandle + ?Sized>(
        window: &W,
        lease: Arc<dyn Any + Send + Sync>,
    ) -> Option<Self> {
        Some(Self::capture(window)?.with_lease(lease))
    }

    pub const fn raw_window_handle(&self) -> RawWindowHandle {
        self.window
    }

    pub const fn raw_display_handle(&self) -> RawDisplayHandle {
        self.display
    }

    /// The opaque keep-alive lease, if the producer deposited one.
    pub fn keep_alive(&self) -> Option<&Arc<dyn Any + Send + Sync>> {
        self.keep_alive.as_ref()
    }
}

impl HasWindowHandle for SurfaceBinding {
    fn window_handle(
        &self,
    ) -> Result<WindowHandle<'_>, raw_window_handle::HandleError> {
        // SAFETY: `borrow_raw` only wraps the already-captured handle value
        // without dereferencing it; the raw handles were captured from the
        // live window this renderer targets (see SurfaceBinding docs), and
        // the returned WindowHandle borrows `self`, so it cannot outlive the
        // handle storage.
        Ok(unsafe { WindowHandle::borrow_raw(self.window) })
    }
}

impl HasDisplayHandle for SurfaceBinding {
    fn display_handle(
        &self,
    ) -> Result<DisplayHandle<'_>, raw_window_handle::HandleError> {
        // SAFETY: `borrow_raw` only wraps the already-captured display handle
        // value without dereferencing it; the captured value was obtained from
        // the live display source (see SurfaceBinding docs), and the returned
        // DisplayHandle borrows `self`, so it cannot outlive the handle
        // storage.
        Ok(unsafe { DisplayHandle::borrow_raw(self.display) })
    }
}
