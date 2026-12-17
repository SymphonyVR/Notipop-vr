use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;

use openvr_sys as sys;

use crate::config::OverlayConfig;
use crate::vr::{
    VrError, VrPresenter, VrRuntimeStatus, compute_hmd_matched_resolution, headset_relative_matrix,
};

const OVERLAY_KEY: &CStr = c"nexavr.notifications.overlay";
const OVERLAY_NAME: &CStr = c"VR Notifications";
const APP_KEY: &CStr = c"nexavr.notifications.overlay";

/// Native SteamVR overlay presenter using OpenVR's `VRApplication_Overlay` mode and
/// raw RGBA8 pixel submission (`IVROverlay::SetOverlayRaw`), avoiding any application-owned
/// GPU device or swapchain overhead.
pub struct SteamVrOverlay {
    system: *mut sys::VR_IVRSystem_FnTable,
    overlay: *mut sys::VR_IVROverlay_FnTable,
    applications: *mut sys::VR_IVRApplications_FnTable,
    handle: sys::VROverlayHandle_t,
    hmd_eye_width: u32,
    hmd_tan_span_x: f32,
    visible: bool,
    initialized: bool,
}

impl Default for SteamVrOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl SteamVrOverlay {
    pub fn new() -> Self {
        Self {
            system: std::ptr::null_mut(),
            overlay: std::ptr::null_mut(),
            applications: std::ptr::null_mut(),
            handle: 0,
            hmd_eye_width: 0,
            hmd_tan_span_x: 0.0,
            visible: false,
            initialized: false,
        }
    }

    /// Check whether SteamVR runtime is installed on this system without starting it.
    pub fn is_runtime_installed() -> bool {
        // SAFETY: Pure OpenVR query with no preconditions.
        unsafe { sys::VR_IsRuntimeInstalled() }
    }

    /// Check whether an HMD is currently reported present by OpenVR.
    pub fn is_hmd_present() -> bool {
        // SAFETY: Pure OpenVR query with no preconditions.
        unsafe { sys::VR_IsHmdPresent() }
    }

    /// Register or toggle optional SteamVR auto-launch for `manifest_path`.
    pub fn set_autostart_manifest(&self, manifest_path: &Path, enable: bool) -> Result<(), VrError> {
        if !self.initialized || self.applications.is_null() {
            return Err(VrError::RuntimeNotRunning(
                "SteamVR is not connected; cannot update autostart manifest".into(),
            ));
        }
        let abs = std::fs::canonicalize(manifest_path)
            .unwrap_or_else(|_| manifest_path.to_path_buf());
        let raw = abs.to_string_lossy();
        let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        let c_path = CString::new(clean)
            .map_err(|_| VrError::OverlayError("manifest path contains interior NUL".into()))?;

        // SAFETY: `self.applications` was returned non-null by `VR_GetGenericInterface`
        // while the OpenVR session is active.
        unsafe {
            let apps = &*self.applications;
            if let Some(add_fn) = apps.AddApplicationManifest {
                let err = add_fn(c_path.as_ptr() as *mut c_char, false);
                if err != sys::EVRApplicationError_VRApplicationError_None {
                    return Err(VrError::OverlayError(format!(
                        "AddApplicationManifest failed (code {err})"
                    )));
                }
            }
            if let Some(auto_fn) = apps.SetApplicationAutoLaunch {
                let err = auto_fn(APP_KEY.as_ptr() as *mut c_char, enable);
                if err != sys::EVRApplicationError_VRApplicationError_None {
                    return Err(VrError::OverlayError(format!(
                        "SetApplicationAutoLaunch failed (code {err})"
                    )));
                }
            }
        }
        Ok(())
    }

    fn cache_hmd_angular_metrics(&mut self) {
        if self.system.is_null() {
            return;
        }
        // SAFETY: `self.system` is non-null while OpenVR is initialized.
        unsafe {
            let sys_tbl = &*self.system;
            let mut eye_w: u32 = 0;
            let mut eye_h: u32 = 0;
            if let Some(rt_fn) = sys_tbl.GetRecommendedRenderTargetSize {
                rt_fn(&mut eye_w, &mut eye_h);
            }
            let mut left: f32 = 0.0;
            let mut right: f32 = 0.0;
            let mut top: f32 = 0.0;
            let mut bottom: f32 = 0.0;
            if let Some(proj_fn) = sys_tbl.GetProjectionRaw {
                proj_fn(
                    sys::EVREye_Eye_Left,
                    &mut left,
                    &mut right,
                    &mut top,
                    &mut bottom,
                );
            }
            let span_x = (right - left).abs();
            if eye_w > 0 && span_x.is_finite() && span_x > 0.1 {
                self.hmd_eye_width = eye_w;
                self.hmd_tan_span_x = span_x;
            }
        }
    }

    fn fetch_fn_table<T>(version_bytes: &[u8]) -> Result<*mut T, VrError> {
        let version = CStr::from_bytes_until_nul(version_bytes)
            .map_err(|_| VrError::OverlayError("invalid OpenVR interface version string".into()))?;
        let mut key = Vec::with_capacity(8 + version.to_bytes_with_nul().len());
        key.extend_from_slice(b"FnTable:");
        key.extend_from_slice(version.to_bytes_with_nul());

        let mut err: sys::EVRInitError = sys::EVRInitError_VRInitError_None;
        // SAFETY: `key` is NUL-terminated and `err` is a valid mutable pointer.
        let ptr = unsafe { sys::VR_GetGenericInterface(key.as_ptr() as *const c_char, &mut err) };
        if err != sys::EVRInitError_VRInitError_None || ptr == 0 {
            return Err(VrError::OverlayError(format!(
                "VR_GetGenericInterface({:?}) failed: {}",
                version,
                init_error_string(err)
            )));
        }
        Ok(ptr as *mut T)
    }
}

impl VrPresenter for SteamVrOverlay {
    fn is_connected(&self) -> bool {
        self.initialized && !self.overlay.is_null() && self.handle != 0
    }

    fn try_connect(&mut self, config: &OverlayConfig) -> Result<bool, VrError> {
        if self.is_connected() {
            return Ok(true);
        }
        if !Self::is_runtime_installed() {
            return Err(VrError::RuntimeNotInstalled);
        }

        let mut err: sys::EVRInitError = sys::EVRInitError_VRInitError_None;
        // SAFETY: Initializes OpenVR in lightweight overlay mode (`VRApplication_Overlay`)
        // without creating a scene compositor or launching games.
        let _token = unsafe {
            sys::VR_InitInternal(&mut err, sys::EVRApplicationType_VRApplication_Overlay)
        };
        if err != sys::EVRInitError_VRInitError_None {
            return Err(VrError::RuntimeNotRunning(init_error_string(err)));
        }
        self.initialized = true;

        let system = match Self::fetch_fn_table::<sys::VR_IVRSystem_FnTable>(sys::IVRSystem_Version)
        {
            Ok(p) => p,
            Err(e) => {
                self.shutdown();
                return Err(e);
            }
        };
        let overlay =
            match Self::fetch_fn_table::<sys::VR_IVROverlay_FnTable>(sys::IVROverlay_Version) {
                Ok(p) => p,
                Err(e) => {
                    self.shutdown();
                    return Err(e);
                }
            };
        // Applications interface is optional (used only if autostart is toggled).
        let applications = Self::fetch_fn_table::<sys::VR_IVRApplications_FnTable>(
            sys::IVRApplications_Version,
        )
        .unwrap_or(std::ptr::null_mut());

        self.system = system;
        self.overlay = overlay;
        self.applications = applications;
        self.cache_hmd_angular_metrics();

        let mut handle: sys::VROverlayHandle_t = 0;
        // SAFETY: `overlay` is non-null and OpenVR is initialized; static C strings are valid.
        let create_fn = unsafe { (*self.overlay).CreateOverlay };
        let Some(create_fn) = create_fn else {
            self.shutdown();
            return Err(VrError::OverlayError(
                "IVROverlay::CreateOverlay missing in fn table".into(),
            ));
        };
        let create_err = unsafe {
            create_fn(
                OVERLAY_KEY.as_ptr() as *mut c_char,
                OVERLAY_NAME.as_ptr() as *mut c_char,
                &mut handle,
            )
        };

        if create_err != sys::EVROverlayError_VROverlayError_None || handle == 0 {
            self.shutdown();
            return Err(VrError::OverlayError(format!(
                "CreateOverlay failed (code {create_err})"
            )));
        }
        self.handle = handle;

        if let Err(e) = self.configure_overlay(config) {
            self.shutdown();
            return Err(e);
        }
        let _ = self.hide();
        Ok(true)
    }

    fn poll_runtime_events(&mut self) -> VrRuntimeStatus {
        if !self.is_connected() || self.system.is_null() {
            return VrRuntimeStatus::Disconnected;
        }
        // Bounded drain: inspect pending OpenVR runtime lifecycle events (such as SteamVR Quit).
        // Never polls controllers or runs a frame loop.
        let mut quit = false;
        // SAFETY: `self.system` is valid while `self.initialized` is true.
        unsafe {
            let sys_tbl = &*self.system;
            if let Some(poll_fn) = sys_tbl.PollNextEvent {
                let mut event = std::mem::zeroed::<sys::VREvent_t>();
                let event_size = std::mem::size_of::<sys::VREvent_t>() as u32;
                for _ in 0..32 {
                    if !poll_fn(&mut event, event_size) {
                        break;
                    }
                    if event.eventType == sys::EVREventType_VREvent_Quit as u32 {
                        if let Some(ack_fn) = sys_tbl.AcknowledgeQuit_Exiting {
                            ack_fn();
                        }
                        quit = true;
                        break;
                    }
                }
            }
        }
        if quit {
            self.shutdown();
            return VrRuntimeStatus::QuitRequested;
        }
        VrRuntimeStatus::Connected
    }

    fn configure_overlay(&mut self, config: &OverlayConfig) -> Result<(), VrError> {
        if !self.is_connected() {
            return Err(VrError::RuntimeNotRunning("SteamVR not connected".into()));
        }
        let matrix = headset_relative_matrix(
            config.position_meters,
            config.pitch_deg,
            config.yaw_deg,
        );
        let mut hmd_mat = sys::HmdMatrix34_t { m: matrix };

        // SAFETY: `self.overlay` and `self.handle` are valid while `self.is_connected()`.
        unsafe {
            let ov = &*self.overlay;
            if let Some(width_fn) = ov.SetOverlayWidthInMeters {
                let err = width_fn(self.handle, config.physical_width_meters);
                if err != sys::EVROverlayError_VROverlayError_None {
                    return Err(VrError::OverlayError(format!(
                        "SetOverlayWidthInMeters failed (code {err})"
                    )));
                }
            }
            if let Some(xform_fn) = ov.SetOverlayTransformTrackedDeviceRelative {
                let err = xform_fn(
                    self.handle,
                    sys::k_unTrackedDeviceIndex_Hmd,
                    &mut hmd_mat,
                );
                if err != sys::EVROverlayError_VROverlayError_None {
                    return Err(VrError::OverlayError(format!(
                        "SetOverlayTransformTrackedDeviceRelative failed (code {err})"
                    )));
                }
            }
            if let Some(alpha_fn) = ov.SetOverlayAlpha {
                let err = alpha_fn(self.handle, config.opacity);
                if err != sys::EVROverlayError_VROverlayError_None {
                    return Err(VrError::OverlayError(format!(
                        "SetOverlayAlpha failed (code {err})"
                    )));
                }
            }
            if let Some(flag_fn) = ov.SetOverlayFlag {
                let err = flag_fn(
                    self.handle,
                    sys::VROverlayFlags_IsPremultiplied,
                    config.premultiplied_alpha,
                );
                if err != sys::EVROverlayError_VROverlayError_None {
                    return Err(VrError::OverlayError(format!(
                        "SetOverlayFlag(IsPremultiplied) failed (code {err})"
                    )));
                }
            }
            // Explicitly declare sRGB (`ColorSpace_Gamma`) so SteamVR decodes to linear
            // before bilinear filtering instead of darkening thin light-on-dark glyph edges.
            if let Some(cs_fn) = ov.SetOverlayTextureColorSpace {
                let err = cs_fn(self.handle, sys::EColorSpace_ColorSpace_Gamma);
                if err != sys::EVROverlayError_VROverlayError_None {
                    return Err(VrError::OverlayError(format!(
                        "SetOverlayTextureColorSpace failed (code {err})"
                    )));
                }
            }
            if let Some(curve_fn) = ov.SetOverlayCurvature {
                let curvature = if config.curvature.is_finite() {
                    config.curvature.clamp(0.0, 1.0)
                } else {
                    0.15
                };
                let err = curve_fn(self.handle, curvature);
                if err != sys::EVROverlayError_VROverlayError_None {
                    return Err(VrError::OverlayError(format!(
                        "SetOverlayCurvature failed (code {err})"
                    )));
                }
            }
        }
        Ok(())
    }

    fn recommended_overlay_resolution(&self, config: &OverlayConfig) -> Option<(u32, u32)> {
        if !self.is_connected() || self.hmd_eye_width == 0 {
            return None;
        }
        compute_hmd_matched_resolution(self.hmd_eye_width, self.hmd_tan_span_x, config)
    }

    fn submit_rgba8(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<(), VrError> {
        if !self.is_connected() {
            return Err(VrError::RuntimeNotRunning("SteamVR not connected".into()));
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or(VrError::InvalidPayload("dimensions overflow"))?;
        if width == 0 || height == 0 || rgba.len() != expected {
            return Err(VrError::InvalidPayload("RGBA8 slice length mismatch"));
        }

        // SAFETY: `rgba` is a valid byte slice of length `width * height * 4` and OpenVR's
        // `SetOverlayRaw` reads synchronously before returning without mutating the buffer.
        let err = unsafe {
            let ov = &*self.overlay;
            let set_raw = ov.SetOverlayRaw.ok_or_else(|| {
                VrError::OverlayError("IVROverlay::SetOverlayRaw missing in fn table".into())
            })?;
            set_raw(
                self.handle,
                rgba.as_ptr() as *mut c_void,
                width,
                height,
                4,
            )
        };
        if err != sys::EVROverlayError_VROverlayError_None {
            return Err(VrError::OverlayError(format!(
                "SetOverlayRaw failed (code {err})"
            )));
        }
        Ok(())
    }

    fn set_alpha(&mut self, alpha: f32) -> Result<(), VrError> {
        if !self.is_connected() {
            return Err(VrError::RuntimeNotRunning("SteamVR not connected".into()));
        }
        let clamped = if alpha.is_finite() {
            alpha.clamp(0.0, 1.0)
        } else {
            0.0
        };
        // SAFETY: `self.overlay` and `self.handle` are valid while connected.
        let err = unsafe {
            let ov = &*self.overlay;
            let alpha_fn = ov.SetOverlayAlpha.ok_or_else(|| {
                VrError::OverlayError("IVROverlay::SetOverlayAlpha missing in fn table".into())
            })?;
            alpha_fn(self.handle, clamped)
        };
        if err != sys::EVROverlayError_VROverlayError_None {
            return Err(VrError::OverlayError(format!(
                "SetOverlayAlpha failed (code {err})"
            )));
        }
        Ok(())
    }

    fn show(&mut self) -> Result<(), VrError> {
        if !self.is_connected() {
            return Err(VrError::RuntimeNotRunning("SteamVR not connected".into()));
        }
        // SAFETY: `self.overlay` and `self.handle` are valid while connected.
        let err = unsafe {
            let ov = &*self.overlay;
            let show_fn = ov.ShowOverlay.ok_or_else(|| {
                VrError::OverlayError("IVROverlay::ShowOverlay missing in fn table".into())
            })?;
            show_fn(self.handle)
        };
        if err != sys::EVROverlayError_VROverlayError_None {
            return Err(VrError::OverlayError(format!(
                "ShowOverlay failed (code {err})"
            )));
        }
        self.visible = true;
        Ok(())
    }

    fn hide(&mut self) -> Result<(), VrError> {
        if !self.is_connected() {
            return Ok(());
        }
        // SAFETY: `self.overlay` and `self.handle` are valid while connected.
        let err = unsafe {
            let ov = &*self.overlay;
            let hide_fn = ov.HideOverlay.ok_or_else(|| {
                VrError::OverlayError("IVROverlay::HideOverlay missing in fn table".into())
            })?;
            hide_fn(self.handle)
        };
        if err != sys::EVROverlayError_VROverlayError_None {
            return Err(VrError::OverlayError(format!(
                "HideOverlay failed (code {err})"
            )));
        }
        self.visible = false;
        Ok(())
    }

    fn shutdown(&mut self) {
        if self.initialized {
            if !self.overlay.is_null() && self.handle != 0 {
                // SAFETY: Valid overlay handle owned by this instance before `VR_ShutdownInternal`.
                unsafe {
                    let ov = &*self.overlay;
                    if let Some(hide_fn) = ov.HideOverlay {
                        let _ = hide_fn(self.handle);
                    }
                    if let Some(destroy_fn) = ov.DestroyOverlay {
                        let _ = destroy_fn(self.handle);
                    }
                }
            }
            // SAFETY: Paired 1:1 with `VR_InitInternal`.
            unsafe {
                sys::VR_ShutdownInternal();
            }
        }
        self.handle = 0;
        self.hmd_eye_width = 0;
        self.hmd_tan_span_x = 0.0;
        self.overlay = std::ptr::null_mut();
        self.system = std::ptr::null_mut();
        self.applications = std::ptr::null_mut();
        self.visible = false;
        self.initialized = false;
    }
}

impl Drop for SteamVrOverlay {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn init_error_string(err: sys::EVRInitError) -> String {
    // SAFETY: OpenVR returns a static NUL-terminated ASCII description pointer.
    unsafe {
        let ptr = sys::VR_GetVRInitErrorAsEnglishDescription(err);
        if ptr.is_null() {
            format!("EVRInitError({err})")
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}
