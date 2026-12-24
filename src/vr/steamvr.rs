use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;

use openvr_sys as sys;

use crate::config::OverlayConfig;
use crate::vr::{
    DashboardEvent, VrError, VrPresenter, VrRuntimeStatus, compute_hmd_matched_resolution,
    headset_relative_matrix,
};

const OVERLAY_KEY: &CStr = c"nexavr.notifications.overlay";
const OVERLAY_NAME: &CStr = c"Notipop-VR";
const DASHBOARD_KEY: &CStr = c"nexavr.notifications.settings";
const DASHBOARD_NAME: &CStr = c"Notipop-VR";
const APP_KEY: &CStr = c"nexavr.notifications.overlay";
const DASHBOARD_WIDTH_METERS: f32 = 1.85;
const DASHBOARD_PIXEL_W: f32 = 1024.0;
const DASHBOARD_PIXEL_H: f32 = 720.0;

/// Native SteamVR overlay presenter using OpenVR's `VRApplication_Overlay` mode and
/// raw RGBA8 pixel submission (`IVROverlay::SetOverlayRaw`), avoiding any application-owned
/// GPU device or swapchain overhead.
pub struct SteamVrOverlay {
    system: *mut sys::VR_IVRSystem_FnTable,
    overlay: *mut sys::VR_IVROverlay_FnTable,
    applications: *mut sys::VR_IVRApplications_FnTable,
    handle: sys::VROverlayHandle_t,
    dashboard_handle: sys::VROverlayHandle_t,
    thumbnail_handle: sys::VROverlayHandle_t,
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
            dashboard_handle: 0,
            thumbnail_handle: 0,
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

    /// Check whether `vrserver.exe` is already running so calling `VR_InitInternal` with
    /// `VRApplication_Overlay` never auto-launches SteamVR while it is closed.
    pub fn is_vrserver_running() -> bool {
        #[cfg(target_os = "windows")]
        {
            find_windows_process_pid("vrserver.exe").is_some()
        }
        #[cfg(not(target_os = "windows"))]
        {
            true
        }
    }

    /// Whether a *fresh* SteamVR session is available to attach to: `vrserver.exe` must be
    /// running AND must not be the instance we were connected to when SteamVR shut down.
    /// A dying `vrserver.exe` lingers for several seconds after Quit; attaching to it makes
    /// OpenVR's client respawn a brand-new `vrserver.exe`/`vrmonitor.exe` (auto-relaunch bug).
    fn fresh_vrserver_available() -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            let Some(pid) = find_windows_process_pid("vrserver.exe") else {
                return Err("vrserver.exe is not running".into());
            };
            let stale = STALE_VRSERVER_PID.load(std::sync::atomic::Ordering::Acquire);
            if stale != 0 && stale == pid {
                return Err("previous vrserver.exe is still shutting down".into());
            }
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(())
        }
    }

    /// Generate (or atomically refresh) a standalone SteamVR `.vrmanifest` pointing to `current_exe()`.
    fn write_autostart_manifest_for_current_exe() -> Result<std::path::PathBuf, VrError> {
        let exe = std::env::current_exe()
            .map_err(|e| VrError::OverlayError(format!("failed to locate current exe: {e}")))?;
        let base_dir = std::env::var_os("LOCALAPPDATA")
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| exe.parent().map(std::path::Path::to_path_buf))
            .ok_or_else(|| VrError::OverlayError("cannot resolve SteamVR manifest directory".into()))?;
        let manifest_dir = base_dir.join("vr-notifications").join("steamvr");
        std::fs::create_dir_all(&manifest_dir).map_err(|e| {
            VrError::OverlayError(format!("failed to create SteamVR manifest dir: {e}"))
        })?;
        let manifest_path = manifest_dir.join("vr-notifications.vrmanifest");
        let exe_clean = clean_windows_path(&exe)?;
        let exe_json = json_escape(&exe_clean);
        let contents = format!(
            "{{\n  \"source\": \"builtin\",\n  \"applications\": [\n    {{\n      \"app_key\": \"nexavr.notifications.overlay\",\n      \"launch_type\": \"binary\",\n      \"binary_path_windows\": \"{exe_json}\",\n      \"is_dashboard_overlay\": true,\n      \"strings\": {{\n        \"en_us\": {{\n          \"name\": \"Notipop-VR\",\n          \"description\": \"Notipop-VR — Lightweight OS notification forwarder powered by NexaEngine Embedded\"\n        }}\n      }}\n    }}\n  ]\n}}\n"
        );
        // Skip disk write when the manifest on disk already matches verbatim.
        if std::fs::read_to_string(&manifest_path).ok().as_deref() != Some(contents.as_str()) {
            let tmp_path = manifest_dir.join(format!(
                "vr-notifications.vrmanifest.{}.tmp",
                std::process::id()
            ));
            let write_res = (|| -> std::io::Result<()> {
                use std::io::Write as _;
                let mut f = std::fs::File::create(&tmp_path)?;
                f.write_all(contents.as_bytes())?;
                f.sync_all()?;
                drop(f);
                std::fs::rename(&tmp_path, &manifest_path)?;
                Ok(())
            })();
            if let Err(err) = write_res {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(VrError::OverlayError(format!(
                    "failed to write SteamVR manifest atomically: {err}"
                )));
            }
        }
        Ok(manifest_path)
    }

    fn require_applications_tbl(&self) -> Result<&sys::VR_IVRApplications_FnTable, VrError> {
        if !self.initialized || self.applications.is_null() {
            return Err(VrError::RuntimeNotRunning(
                "SteamVR IVRApplications interface unavailable".into(),
            ));
        }
        // SAFETY: `self.applications` was returned non-null by `VR_GetGenericInterface`
        // and remains valid while `self.initialized` is true.
        Ok(unsafe { &*self.applications })
    }

    fn add_application_manifest(&self, manifest_path: &Path) -> Result<(), VrError> {
        let abs = std::fs::canonicalize(manifest_path).map_err(|e| {
            VrError::OverlayError(format!("failed to canonicalize manifest path: {e}"))
        })?;
        let clean = clean_windows_path(&abs)?;
        let c_path = CString::new(clean)
            .map_err(|_| VrError::OverlayError("manifest path contains interior NUL".into()))?;
        let apps = self.require_applications_tbl()?;
        let add_fn = apps.AddApplicationManifest.ok_or_else(|| {
            VrError::OverlayError("IVRApplications::AddApplicationManifest missing in fn table".into())
        })?;
        // SAFETY: `apps` is valid while connected and `c_path` is NUL-terminated.
        let err = unsafe { add_fn(c_path.as_ptr() as *mut c_char, false) };
        if err != sys::EVRApplicationError_VRApplicationError_None {
            return Err(VrError::OverlayError(format!(
                "AddApplicationManifest failed (code {err})"
            )));
        }
        Ok(())
    }

    /// Ensure the standalone executable's manifest is registered with SteamVR.
    /// Sets `SetApplicationAutoLaunch(default_enable)` only on first registration so
    /// subsequent changes made by the user in SteamVR's own Startup Overlay Apps menu are respected.
    pub fn ensure_autostart_registered_impl(&self, default_enable: bool) -> Result<(), VrError> {
        let apps = self.require_applications_tbl()?;
        let installed_fn = apps.IsApplicationInstalled.ok_or_else(|| {
            VrError::OverlayError("IVRApplications::IsApplicationInstalled missing in fn table".into())
        })?;
        let manifest_path = Self::write_autostart_manifest_for_current_exe()?;
        // SAFETY: `apps` is valid while connected and `APP_KEY` is a static C string.
        let already_installed = unsafe { installed_fn(APP_KEY.as_ptr() as *mut c_char) };
        if !already_installed {
            self.set_autostart_manifest(&manifest_path, default_enable)?;
        } else {
            self.add_application_manifest(&manifest_path)?;
        }
        Ok(())
    }

    /// Explicitly register the standalone manifest and set SteamVR auto-launch on or off.
    pub fn set_autostart_enabled_impl(&self, enable: bool) -> Result<(), VrError> {
        let _ = self.require_applications_tbl()?;
        let manifest_path = Self::write_autostart_manifest_for_current_exe()?;
        self.set_autostart_manifest(&manifest_path, enable)
    }

    /// Query SteamVR's actual `GetApplicationAutoLaunch` state when installed and connected.
    pub fn is_autostart_enabled_impl(&self) -> Option<bool> {
        let apps = self.require_applications_tbl().ok()?;
        let installed_fn = apps.IsApplicationInstalled?;
        let get_fn = apps.GetApplicationAutoLaunch?;
        // SAFETY: `apps` is valid while connected and `APP_KEY` is a static C string.
        unsafe {
            installed_fn(APP_KEY.as_ptr() as *mut c_char)
                .then(|| get_fn(APP_KEY.as_ptr() as *mut c_char))
        }
    }

    /// Register or toggle optional SteamVR auto-launch for `manifest_path`.
    pub fn set_autostart_manifest(&self, manifest_path: &Path, enable: bool) -> Result<(), VrError> {
        self.add_application_manifest(manifest_path)?;
        let apps = self.require_applications_tbl()?;
        let auto_fn = apps.SetApplicationAutoLaunch.ok_or_else(|| {
            VrError::OverlayError("IVRApplications::SetApplicationAutoLaunch missing in fn table".into())
        })?;
        // SAFETY: `apps` is valid while connected and `APP_KEY` is a static C string.
        let err = unsafe { auto_fn(APP_KEY.as_ptr() as *mut c_char, enable) };
        if err != sys::EVRApplicationError_VRApplicationError_None {
            return Err(VrError::OverlayError(format!(
                "SetApplicationAutoLaunch failed (code {err})"
            )));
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
        if let Err(reason) = Self::fresh_vrserver_available() {
            return Err(VrError::RuntimeNotRunning(reason));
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

        // Create the optional Standable-style SteamVR Dashboard taskbar tab.
        // We upload only the tiny 128x128 taskbar thumbnail now; the main settings texture
        // remains unallocated (0 B) until the user actually clicks our tab.
        self.init_dashboard_overlay();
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

    fn is_dashboard_visible(&self) -> bool {
        if !self.is_connected() || self.dashboard_handle == 0 {
            return false;
        }
        // SAFETY: `self.overlay` is valid while `self.is_connected()`.
        unsafe {
            let ov = &*self.overlay;
            ov.IsDashboardVisible.is_some_and(|f| f())
        }
    }

    fn is_dashboard_tab_active(&self) -> bool {
        if !self.is_connected() || self.dashboard_handle == 0 {
            return false;
        }
        // SAFETY: `self.overlay` and `self.dashboard_handle` are valid while connected.
        // Callers check `is_dashboard_visible()` first, so only query `IsActiveDashboardOverlay` here.
        unsafe {
            let ov = &*self.overlay;
            ov.IsActiveDashboardOverlay
                .is_some_and(|f| f(self.dashboard_handle))
        }
    }

    fn poll_dashboard_events(&mut self, out: &mut Vec<DashboardEvent>) {
        out.clear();
        if !self.is_connected() || self.dashboard_handle == 0 {
            return;
        }
        // SAFETY: `self.overlay` and `self.dashboard_handle` are valid while connected.
        unsafe {
            let ov = &*self.overlay;
            let Some(poll_fn) = ov.PollNextOverlayEvent else {
                return;
            };
            let mut event = std::mem::zeroed::<sys::VREvent_t>();
            let event_size = std::mem::size_of::<sys::VREvent_t>() as u32;
            let left_btn = sys::EVRMouseButton_VRMouseButton_Left as u32;
            for _ in 0..64 {
                if !poll_fn(self.dashboard_handle, &mut event, event_size) {
                    break;
                }
                match event.eventType {
                    t if t == sys::EVREventType_VREvent_OverlayShown as u32 => {
                        out.push(DashboardEvent::Shown);
                    }
                    t if t == sys::EVREventType_VREvent_OverlayHidden as u32 => {
                        out.push(DashboardEvent::Hidden);
                    }
                    t if t == sys::EVREventType_VREvent_MouseMove as u32 => {
                        let m = event.data.mouse;
                        out.push(DashboardEvent::PointerMove {
                            x: m.x,
                            y: DASHBOARD_PIXEL_H - m.y,
                        });
                    }
                    t if t == sys::EVREventType_VREvent_MouseButtonDown as u32 => {
                        let m = event.data.mouse;
                        if (m.button & left_btn) != 0 {
                            out.push(DashboardEvent::PointerDown {
                                x: m.x,
                                y: DASHBOARD_PIXEL_H - m.y,
                            });
                        }
                    }
                    t if t == sys::EVREventType_VREvent_MouseButtonUp as u32 => {
                        let m = event.data.mouse;
                        if (m.button & left_btn) != 0 {
                            out.push(DashboardEvent::PointerUp {
                                x: m.x,
                                y: DASHBOARD_PIXEL_H - m.y,
                            });
                        }
                    }
                    t if t == sys::EVREventType_VREvent_FocusLeave as u32 => {
                        out.push(DashboardEvent::PointerLeave);
                    }
                    _ => {}
                }
            }
        }
    }

    fn submit_dashboard_rgba8(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), VrError> {
        if !self.is_connected() || self.dashboard_handle == 0 {
            return Err(VrError::RuntimeNotRunning(
                "SteamVR dashboard overlay not available".into(),
            ));
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or(VrError::InvalidPayload("dashboard dimensions overflow"))?;
        if width == 0 || height == 0 || rgba.len() != expected {
            return Err(VrError::InvalidPayload("dashboard RGBA8 slice length mismatch"));
        }

        // SAFETY: `rgba` matches `width * height * 4` and OpenVR reads synchronously.
        let err = unsafe {
            let ov = &*self.overlay;
            let set_raw = ov.SetOverlayRaw.ok_or_else(|| {
                VrError::OverlayError("IVROverlay::SetOverlayRaw missing in fn table".into())
            })?;
            set_raw(
                self.dashboard_handle,
                rgba.as_ptr() as *mut c_void,
                width,
                height,
                4,
            )
        };
        if err != sys::EVROverlayError_VROverlayError_None {
            return Err(VrError::OverlayError(format!(
                "SetOverlayRaw(dashboard) failed (code {err})"
            )));
        }
        Ok(())
    }

    fn clear_dashboard_texture(&mut self) {
        if !self.is_connected() || self.dashboard_handle == 0 {
            return;
        }
        // SAFETY: `self.overlay` and `self.dashboard_handle` are valid while connected.
        unsafe {
            let ov = &*self.overlay;
            if let Some(clear_fn) = ov.ClearOverlayTexture {
                let _ = clear_fn(self.dashboard_handle);
            }
        }
    }

    fn set_visible_in_dashboard(&mut self, visible: bool) -> Result<(), VrError> {
        if !self.is_connected() {
            return Err(VrError::RuntimeNotRunning("SteamVR not connected".into()));
        }
        // SAFETY: `self.overlay` and `self.handle` are valid while connected.
        let err = unsafe {
            let ov = &*self.overlay;
            let flag_fn = ov.SetOverlayFlag.ok_or_else(|| {
                VrError::OverlayError("IVROverlay::SetOverlayFlag missing in fn table".into())
            })?;
            flag_fn(self.handle, sys::VROverlayFlags_VisibleInDashboard, visible)
        };
        if err != sys::EVROverlayError_VROverlayError_None {
            return Err(VrError::OverlayError(format!(
                "SetOverlayFlag(VisibleInDashboard) failed (code {err})"
            )));
        }
        Ok(())
    }

    fn ensure_autostart_registered(&mut self, default_enable: bool) -> Result<(), VrError> {
        self.ensure_autostart_registered_impl(default_enable)
    }

    fn set_autostart_enabled(&mut self, enable: bool) -> Result<(), VrError> {
        self.set_autostart_enabled_impl(enable)
    }

    fn is_autostart_enabled(&self) -> Option<bool> {
        self.is_autostart_enabled_impl()
    }

    fn shutdown(&mut self) {
        if self.initialized {
            // Remember the vrserver instance we are detaching from so reconnect attempts never
            // attach to it while it is still exiting (which would respawn SteamVR).
            #[cfg(target_os = "windows")]
            STALE_VRSERVER_PID.store(
                find_windows_process_pid("vrserver.exe").unwrap_or(0),
                std::sync::atomic::Ordering::Release,
            );
            if !self.overlay.is_null() {
                // SAFETY: Destroy owned overlays before `VR_ShutdownInternal`.
                // Never call `DestroyOverlay` on `thumbnail_handle` — OpenVR owns it
                // and destroys it automatically alongside `dashboard_handle`.
                unsafe {
                    let ov = &*self.overlay;
                    if self.dashboard_handle != 0 {
                        if let Some(clear_fn) = ov.ClearOverlayTexture {
                            let _ = clear_fn(self.dashboard_handle);
                        }
                        if let Some(destroy_fn) = ov.DestroyOverlay {
                            let _ = destroy_fn(self.dashboard_handle);
                        }
                    }
                    if self.handle != 0 {
                        if let Some(hide_fn) = ov.HideOverlay {
                            let _ = hide_fn(self.handle);
                        }
                        if let Some(destroy_fn) = ov.DestroyOverlay {
                            let _ = destroy_fn(self.handle);
                        }
                    }
                }
            }
            // SAFETY: Paired 1:1 with `VR_InitInternal`.
            unsafe {
                sys::VR_ShutdownInternal();
            }
        }
        self.handle = 0;
        self.dashboard_handle = 0;
        self.thumbnail_handle = 0;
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

impl SteamVrOverlay {
    fn init_dashboard_overlay(&mut self) {
        if self.overlay.is_null() {
            return;
        }
        // SAFETY: `self.overlay` is valid while connected; static C strings are valid.
        unsafe {
            let ov = &*self.overlay;
            let Some(create_dash) = ov.CreateDashboardOverlay else {
                return;
            };
            let mut dash_handle: sys::VROverlayHandle_t = 0;
            let mut thumb_handle: sys::VROverlayHandle_t = 0;
            let err = create_dash(
                DASHBOARD_KEY.as_ptr() as *mut c_char,
                DASHBOARD_NAME.as_ptr() as *mut c_char,
                &mut dash_handle,
                &mut thumb_handle,
            );
            if err != sys::EVROverlayError_VROverlayError_None || dash_handle == 0 {
                eprintln!(
                    "warning: CreateDashboardOverlay failed (code {err}); notifications remain active without settings tab"
                );
                return;
            }
            self.dashboard_handle = dash_handle;
            self.thumbnail_handle = thumb_handle;

            if let Some(width_fn) = ov.SetOverlayWidthInMeters {
                let _ = width_fn(dash_handle, DASHBOARD_WIDTH_METERS);
            }
            if let Some(input_fn) = ov.SetOverlayInputMethod {
                let _ = input_fn(dash_handle, sys::VROverlayInputMethod_Mouse);
            }
            if let Some(scale_fn) = ov.SetOverlayMouseScale {
                let mut scale = sys::HmdVector2_t {
                    v: [DASHBOARD_PIXEL_W, DASHBOARD_PIXEL_H],
                };
                let _ = scale_fn(dash_handle, &mut scale);
            }
            if let Some(cs_fn) = ov.SetOverlayTextureColorSpace {
                let _ = cs_fn(dash_handle, sys::EColorSpace_ColorSpace_Gamma);
            }
            if let Some(flag_fn) = ov.SetOverlayFlag {
                let _ = flag_fn(
                    dash_handle,
                    sys::VROverlayFlags_EnableClickStabilization,
                    true,
                );
            }

            if thumb_handle != 0
                && let Some(set_raw) = ov.SetOverlayRaw
            {
                let icon = build_dashboard_thumbnail_rgba8();
                let _ = set_raw(thumb_handle, icon.as_ptr() as *mut c_void, 128, 128, 4);
                // `icon` (64 KiB) drops immediately here; OpenVR owns its copy.
            }
        }
    }
}

/// Convert an OS path to clean UTF-8, stripping Windows verbatim prefixes (`\\?\UNC\` -> `\\`,
/// `\\?\` -> ``) and rejecting non-UTF-8 paths instead of silently replacing surrogates.
fn clean_windows_path(path: &Path) -> Result<String, VrError> {
    let raw = path
        .to_str()
        .ok_or_else(|| VrError::OverlayError("path contains non-UTF-8 characters".into()))?;
    Ok(clean_windows_path_str(raw))
}

fn clean_windows_path_str(raw: &str) -> String {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    }
}

/// Escape a Windows path or string for safe JSON emission without pulling in `serde_json`.
fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Generate a crisp 128x128 RGBA8 taskbar icon (dark rounded slate tile + notification bell badge).
fn build_dashboard_thumbnail_rgba8() -> Vec<u8> {
    const SIZE: usize = 128;
    let mut out = vec![0u8; SIZE * SIZE * 4];
    let half = SIZE as f32 * 0.5;
    let r = 28.0_f32;
    let b = half - r;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let qx = (px - half).abs() - b;
            let qy = (py - half).abs() - b;
            let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let t = py / SIZE as f32;
            let mut cr = 26.0 + (14.0 - 26.0) * t;
            let mut cg = 36.0 + (20.0 - 36.0) * t;
            let mut cb = 58.0 + (34.0 - 58.0) * t;

            // Subtle blue rim highlight.
            if dist > -3.0 {
                let rim = ((dist + 3.0) / 3.0).clamp(0.0, 1.0) * 0.65;
                cr = cr * (1.0 - rim) + 110.0 * rim;
                cg = cg * (1.0 - rim) + 168.0 * rim;
                cb = cb * (1.0 - rim) + 255.0 * rim;
            }

            // Crisp stylized notification card glyph in center.
            let in_card = (26..102).contains(&x) && (42..86).contains(&y);
            let in_accent = (34..40).contains(&x) && (50..78).contains(&y);
            let in_line1 = (48..90).contains(&x) && (54..61).contains(&y);
            let in_line2 = (48..78).contains(&x) && (67..74).contains(&y);
            if in_card {
                cr = 44.0;
                cg = 58.0;
                cb = 86.0;
            }
            if in_accent {
                cr = 96.0;
                cg = 165.0;
                cb = 250.0;
            }
            if in_line1 || in_line2 {
                cr = 240.0;
                cg = 246.0;
                cb = 255.0;
            }
            // Small alert dot on top-right corner of the card glyph.
            let dot_dist = (px - 96.0).hypot(py - 42.0);
            if dot_dist <= 9.5 {
                let dot_cov = (9.5 - dot_dist).clamp(0.0, 1.0);
                cr = cr * (1.0 - dot_cov) + 96.0 * dot_cov;
                cg = cg * (1.0 - dot_cov) + 165.0 * dot_cov;
                cb = cb * (1.0 - dot_cov) + 250.0 * dot_cov;
            }

            let off = (y * SIZE + x) * 4;
            out[off] = cr.clamp(0.0, 255.0) as u8;
            out[off + 1] = cg.clamp(0.0, 255.0) as u8;
            out[off + 2] = cb.clamp(0.0, 255.0) as u8;
            out[off + 3] = (cov * 255.0 + 0.5) as u8;
        }
    }
    out
}

/// PID of the `vrserver.exe` instance active when we last detached from SteamVR (0 = none).
#[cfg(target_os = "windows")]
static STALE_VRSERVER_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(target_os = "windows")]
fn find_windows_process_pid(target_exe: &str) -> Option<u32> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::ProcessStatus::EnumProcesses;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::core::PWSTR;

    let mut pids = vec![0u32; 1024];
    let bytes_returned = loop {
        let mut needed: u32 = 0;
        let byte_len = (pids.len() * std::mem::size_of::<u32>()) as u32;
        // SAFETY: `pids` is a valid writable slice of `u32` and `needed` is valid.
        let ok = unsafe { EnumProcesses(pids.as_mut_ptr(), byte_len, &mut needed) };
        if ok.is_err() {
            return None;
        }
        if needed < byte_len || pids.len() >= 16384 {
            break needed as usize;
        }
        pids.resize(pids.len() * 2, 0);
    };

    let count = bytes_returned / std::mem::size_of::<u32>();
    let mut name_buf = [0u16; 512];
    for &pid in &pids[..count] {
        if pid == 0 {
            continue;
        }
        // SAFETY: `OpenProcess` returns a handle we unconditionally close before continuing.
        let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
        else {
            continue;
        };
        let mut len = name_buf.len() as u32;
        // SAFETY: `handle` is open and `name_buf` has capacity `len` UTF-16 code units.
        let ok = unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(name_buf.as_mut_ptr()),
                &mut len,
            )
        };
        // SAFETY: `handle` was opened above and is never used after this call.
        unsafe {
            let _ = CloseHandle(handle);
        }
        if ok.is_ok() && len > 0 {
            let full = String::from_utf16_lossy(&name_buf[..len as usize]);
            let base = full.rsplit(['\\', '/']).next().unwrap_or(&full);
            if base.eq_ignore_ascii_case(target_exe) {
                return Some(pid);
            }
        }
    }
    None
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

#[cfg(test)]
mod manifest_tests {
    use super::{clean_windows_path_str, json_escape};

    #[test]
    fn clean_windows_path_handles_verbatim_and_unc_prefixes() {
        assert_eq!(
            clean_windows_path_str(r"\\?\C:\Games\vr-notifications.exe"),
            r"C:\Games\vr-notifications.exe"
        );
        assert_eq!(
            clean_windows_path_str(r"\\?\UNC\server\share\vr-notifications.exe"),
            r"\\server\share\vr-notifications.exe"
        );
        assert_eq!(clean_windows_path_str(r"C:\normal.exe"), r"C:\normal.exe");
    }

    #[test]
    fn json_escape_escapes_backslashes_quotes_and_control_chars() {
        assert_eq!(
            json_escape("C:\\a\"b\nc\rd\te\u{0007}"),
            "C:\\\\a\\\"b\\nc\\rd\\te\\u0007"
        );
    }
}
