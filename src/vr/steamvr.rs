use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;

use openvr_sys as sys;

use crate::config::OverlayConfig;
use crate::vr::{
    DashboardEvent, VrError, VrPresenter, VrRuntimeStatus, compute_hmd_matched_resolution,
    headset_relative_matrix, normalize_overlay_eye_width,
};

const OVERLAY_KEY: &CStr = c"nexavr.notifications.overlay";
const OVERLAY_NAME: &CStr = c"Notipop-VR";
const DASHBOARD_KEY: &CStr = c"nexavr.notifications.settings";
const DASHBOARD_NAME: &CStr = c"Notipop-VR";
const DASHBOARD_BUF0_KEY: &CStr = c"nexavr.notifications.settings.buf0";
const DASHBOARD_BUF1_KEY: &CStr = c"nexavr.notifications.settings.buf1";
const APP_KEY: &CStr = c"nexavr.notifications.overlay";
const DASHBOARD_WIDTH_METERS: f32 = 1.85;
const DASHBOARD_PIXEL_W: f32 = 1024.0;
const DASHBOARD_PIXEL_H: f32 = 720.0;
const DASHBOARD_SORT_BACK: u32 = 0;
const DASHBOARD_SORT_FRONT: u32 = 1;
/// Forward clearance from `dashboard_handle`'s tangent center so the active curved (`0.14`)
/// ping-pong overlay clears SteamVR 2.x's dashboard shell edge-to-edge (verified zero clipping).
const DASHBOARD_Z_FRONT_METERS: f32 = 0.008;
/// Retiring slot sits strictly 5 mm behind `new_front` during the brief handoff overlap so the
/// two depth-tested quads can NEVER Z-fight.
const DASHBOARD_Z_BACK_METERS: f32 = 0.003;
/// Curvature matching SteamVR 2.x's dashboard cylinder so outer edges clear the shell without
/// pushing the center far forward in Z (`0.08` clipped at ~50% half-width at `+8 mm`).
const DASHBOARD_SLOT_CURVATURE: f32 = 0.14;
const DASHBOARD_SWAP_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);
/// Safe fraction of the compositor frame right after vsync to issue back-to-back
/// `ShowOverlay(new_front)` + `HideOverlay(old_front)` so both land in the same frame
/// (avoiding both blank/white flashes and double-alpha overlap without changing card alpha).
const DASHBOARD_VSYNC_SAFE_FRACTION: f32 = 0.45;
/// Hard cap waiting for the post-vsync swap window so a missing/bogus vsync clock never stalls
/// (20 ms covers 30 Hz–240 Hz without prematurely dropping out of `Wait` below ~34 Hz).
const DASHBOARD_VSYNC_WAIT_CAP: std::time::Duration = std::time::Duration::from_millis(20);
/// Fallback HMD frame period (90 Hz) when `Prop_DisplayFrequency_Float` is unavailable.
const DEFAULT_HMD_FRAME_PERIOD_S: f32 = 1.0 / 90.0;
const DASHBOARD_MAX_CONSECUTIVE_TIMEOUTS: u8 = 3;
const DASHBOARD_MAX_TRANSFORM_FAILS: u8 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VsyncSwapPhase {
    Ready,
    Wait(std::time::Duration),
}

/// Decide whether the current point in `vrcompositor`'s scanout cycle is safely inside the
/// post-vsync window for an atomic `Show(new) + Hide(old)` swap, or how long to wait until
/// the start of the next frame.
fn vsync_swap_phase(secs_since_vsync: f32, frame_period_s: f32) -> VsyncSwapPhase {
    let period = if frame_period_s.is_finite() && frame_period_s > 0.004 && frame_period_s < 0.05 {
        frame_period_s
    } else {
        DEFAULT_HMD_FRAME_PERIOD_S
    };
    if !secs_since_vsync.is_finite() || secs_since_vsync < 0.0 {
        return VsyncSwapPhase::Ready;
    }
    let wrapped = secs_since_vsync % period;
    if wrapped <= period * DASHBOARD_VSYNC_SAFE_FRACTION {
        VsyncSwapPhase::Ready
    } else {
        let wait_s = (period - wrapped).clamp(0.001, 0.020);
        VsyncSwapPhase::Wait(std::time::Duration::from_secs_f32(wait_s))
    }
}

/// Exact reduced `1024:720` (`64:45`, gcd = 16) invisible anchor texture for `dashboard_handle`
/// so SteamVR keeps `IsActiveDashboardOverlay` active and provides the live anchor transform.
const DASHBOARD_ANCHOR_W: usize = 64;
const DASHBOARD_ANCHOR_H: usize = 45;
static DASHBOARD_ANCHOR_HIT_RGBA: [u8; DASHBOARD_ANCHOR_W * DASHBOARD_ANCHOR_H * 4] = {
    let mut b = [0u8; DASHBOARD_ANCHOR_W * DASHBOARD_ANCHOR_H * 4];
    let mut i = 3;
    while i < b.len() {
        b[i] = 1;
        i += 4;
    }
    b
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DashCoordSpace {
    Normalized,
    Texture,
    MouseScale,
}

#[derive(Debug, Clone, Copy)]
struct DashAnchorPose {
    /// Orthonormal right-handed standing-space rotation+translation matrix (`det = +1`) at the
    /// anchor plane center (before per-slot Z separation offset).
    mat: [[f32; 4]; 3],
    /// Actual world-space physical width in meters (`GetOverlayWidthInMeters * scale`).
    world_width: f32,
}

#[inline]
fn vec3_len(x: f32, y: f32, z: f32) -> f32 {
    (x * x + y * y + z * z).sqrt()
}

#[inline]
fn vec3_dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn vec3_cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Shift an orthonormal pose matrix along its outward normal (`+Z`, column 2) by `z_offset_meters`.
#[inline]
fn offset_pose_along_z(mut mat: [[f32; 4]; 3], z_offset_meters: f32) -> [[f32; 4]; 3] {
    for row in &mut mat {
        row[3] += row[2] * z_offset_meters;
    }
    mat
}

/// Classify `GetTransformForOverlayCoordinates` space using scale-normalized world width
/// (`raw_width * matrix_scale`), invariant across SteamVR dashboard scales (e.g. `0.41`).
fn classify_dash_coord_space(step_meters: f32, world_width: f32) -> Option<DashCoordSpace> {
    if !step_meters.is_finite() || !world_width.is_finite() || world_width <= 0.05 {
        return None;
    }
    let ratio = step_meters / world_width;
    if ratio > 0.5 {
        Some(DashCoordSpace::Normalized)
    } else if ratio > 0.5 / DASHBOARD_ANCHOR_W as f32 {
        Some(DashCoordSpace::Texture)
    } else if ratio > 0.25 / DASHBOARD_PIXEL_W {
        Some(DashCoordSpace::MouseScale)
    } else {
        None
    }
}

/// Extract a strictly right-handed orthonormal pose (`det(R) = +1`) and true world-space width
/// from `GetTransformForOverlayCoordinates`'s potentially scaled dashboard matrix (e.g. `0.41`).
/// Rejects reflected, severely sheared, or anisotropically scaled bases.
fn extract_anchor_pose(
    raw: [[f32; 4]; 3],
    raw_width: f32,
    flip_z: bool,
) -> Option<DashAnchorPose> {
    if !raw_width.is_finite()
        || raw_width <= 0.05
        || !raw.iter().flatten().all(|v| v.is_finite())
    {
        return None;
    }
    let x_len = vec3_len(raw[0][0], raw[1][0], raw[2][0]);
    let y_len = vec3_len(raw[0][1], raw[1][1], raw[2][1]);
    let z_len = vec3_len(raw[0][2], raw[1][2], raw[2][2]);
    if !(0.05..=10.0).contains(&x_len)
        || !(0.05..=10.0).contains(&y_len)
        || !(0.05..=10.0).contains(&z_len)
        || (x_len - y_len).abs() > x_len * 0.05
    {
        return None;
    }
    let u0 = [raw[0][0] / x_len, raw[1][0] / x_len, raw[2][0] / x_len];
    let u1 = [raw[0][1] / y_len, raw[1][1] / y_len, raw[2][1] / y_len];
    let u2 = [raw[0][2] / z_len, raw[1][2] / z_len, raw[2][2] / z_len];
    if vec3_dot(u0, u1).abs() > 0.1
        || vec3_dot(u0, u2).abs() > 0.1
        || vec3_dot(u1, u2).abs() > 0.1
        || vec3_dot(vec3_cross(u0, u1), u2) <= 0.0
    {
        return None;
    }
    let mut z = u2;
    let x_raw = vec3_cross(u1, z);
    let x_norm = vec3_len(x_raw[0], x_raw[1], x_raw[2]);
    if !x_norm.is_finite() || x_norm < 0.5 {
        return None;
    }
    let mut x = [x_raw[0] / x_norm, x_raw[1] / x_norm, x_raw[2] / x_norm];
    let y = vec3_cross(z, x);
    if flip_z {
        x = [-x[0], -x[1], -x[2]];
        z = [-z[0], -z[1], -z[2]];
    }
    let out = [
        [x[0], y[0], z[0], raw[0][3]],
        [x[1], y[1], z[1], raw[1][3]],
        [x[2], y[2], z[2], raw[2][3]],
    ];
    let world_width = (raw_width * x_len).clamp(0.10, 6.0);
    Some(DashAnchorPose {
        mat: out,
        world_width,
    })
}

#[inline]
fn dash_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("NOTIPOP_TRACE_DASHBOARD").is_some_and(|v| v != "0" && !v.is_empty())
    })
}

macro_rules! dash_trace {
    ($($arg:tt)*) => {
        if dash_trace_enabled() {
            eprintln!("[notipop-dash] {}", format_args!($($arg)*));
        }
    };
}

/// Native SteamVR overlay presenter using OpenVR's `VRApplication_Overlay` mode and
/// raw RGBA8 pixel submission (`IVROverlay::SetOverlayRaw`), avoiding any application-owned
/// GPU device or swapchain overhead.
///
/// For the interactive dashboard settings tab, double-buffers across two standalone
/// `VisibleInDashboard | MakeOverlaysInteractiveIfVisible` overlays placed cleanly in front of
/// SteamVR 2.x's curved dashboard shell (`+8 mm` front, `+3 mm` back separation) and swapped
/// atomically inside the post-vsync window so `SetOverlayRaw` never updates the displayed overlay
/// and old/new slots never double-blend at `alpha = 248`.
pub struct SteamVrOverlay {
    system: *mut sys::VR_IVRSystem_FnTable,
    overlay: *mut sys::VR_IVROverlay_FnTable,
    applications: *mut sys::VR_IVRApplications_FnTable,
    handle: sys::VROverlayHandle_t,
    dashboard_handle: sys::VROverlayHandle_t,
    thumbnail_handle: sys::VROverlayHandle_t,
    dash_slots: [sys::VROverlayHandle_t; 2],
    dash_front: usize,
    dash_front_visible: bool,
    dash_pending_slot: Option<usize>,
    dash_pending_loaded: bool,
    dash_pending_loaded_at: Option<std::time::Instant>,
    dash_swap_wake_at: Option<std::time::Instant>,
    dash_pending_timed_out: bool,
    dash_pending_at: Option<std::time::Instant>,
    dash_anchor_seeded: bool,
    dash_direct_texture_live: bool,
    dash_slots_dirty: bool,
    dash_needs_repaint: bool,
    dash_pingpong_failed: bool,
    dash_logged_direct_fallback: bool,
    dash_consecutive_timeouts: u8,
    dash_transform_fail_count: u8,
    dash_anchor_fail_count: u8,
    dash_coord_space: Option<DashCoordSpace>,
    dash_flip_z: Option<bool>,
    dash_slot_mat: [Option<[[f32; 4]; 3]>; 2],
    dash_slot_width: [f32; 2],
    dash_queued_dims: Option<(u32, u32)>,
    dash_queued_rgba: Vec<u8>,
    hmd_eye_width: u32,
    hmd_tan_span_x: f32,
    hmd_frame_period_s: f32,
    base_width_meters: f32,
    connected_vrserver_pid: u32,
    close_requested: bool,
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
            dash_slots: [0, 0],
            dash_front: 0,
            dash_front_visible: false,
            dash_pending_slot: None,
            dash_pending_loaded: false,
            dash_pending_loaded_at: None,
            dash_swap_wake_at: None,
            dash_pending_timed_out: false,
            dash_pending_at: None,
            dash_anchor_seeded: false,
            dash_direct_texture_live: false,
            dash_slots_dirty: false,
            dash_needs_repaint: false,
            dash_pingpong_failed: false,
            dash_logged_direct_fallback: false,
            dash_consecutive_timeouts: 0,
            dash_transform_fail_count: 0,
            dash_anchor_fail_count: 0,
            dash_coord_space: None,
            dash_flip_z: None,
            dash_slot_mat: [None, None],
            dash_slot_width: [0.0, 0.0],
            dash_queued_dims: None,
            dash_queued_rgba: Vec::new(),
            hmd_eye_width: 0,
            hmd_tan_span_x: 0.0,
            hmd_frame_period_s: DEFAULT_HMD_FRAME_PERIOD_S,
            base_width_meters: OverlayConfig::default().physical_width_meters,
            connected_vrserver_pid: 0,
            close_requested: false,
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
            matches!(
                probe_windows_process_pid("vrserver.exe"),
                VrServerProbe::Running(_)
            )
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
    fn fresh_vrserver_available() -> Result<u32, String> {
        #[cfg(target_os = "windows")]
        {
            let probe = probe_windows_process_pid("vrserver.exe");
            let stale = STALE_VRSERVER_PID.load(std::sync::atomic::Ordering::Acquire);
            let (decision, next_stale) = evaluate_vrserver_probe(probe, stale);
            if next_stale != stale {
                STALE_VRSERVER_PID.store(next_stale, std::sync::atomic::Ordering::Release);
            }
            decision.map_err(str::to_owned)
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(0)
        }
    }

    /// Bounded drain of OpenVR system events looking for `VREvent_Quit`.
    /// Acknowledges quit via `AcknowledgeQuit_Exiting` and returns `true` if SteamVR is exiting.
    fn drain_quit_event(&self) -> bool {
        if !self.initialized || self.system.is_null() {
            return false;
        }
        // SAFETY: `self.system` is valid while `self.initialized` is true.
        unsafe {
            let sys_tbl = &*self.system;
            if let Some(poll_fn) = sys_tbl.PollNextEvent {
                let mut event = std::mem::zeroed::<sys::VREvent_t>();
                let event_size = std::mem::size_of::<sys::VREvent_t>() as u32;
                for _ in 0..256 {
                    if !poll_fn(&mut event, event_size) {
                        break;
                    }
                    if event.eventType == sys::EVREventType_VREvent_Quit as u32 {
                        if let Some(ack_fn) = sys_tbl.AcknowledgeQuit_Exiting {
                            ack_fn();
                        }
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Record the currently attached `vrserver.exe` PID as stale so reconnect attempts wait
    /// until the dying process exits instead of respawning SteamVR.
    fn mark_connected_vrserver_stale(&mut self) {
        #[cfg(target_os = "windows")]
        {
            let pid = if self.connected_vrserver_pid != 0 {
                self.connected_vrserver_pid
            } else {
                match probe_windows_process_pid("vrserver.exe") {
                    VrServerProbe::Running(pid) => pid,
                    VrServerProbe::NotFound | VrServerProbe::Unknown => 0,
                }
            };
            if pid != 0 {
                STALE_VRSERVER_PID.store(pid, std::sync::atomic::Ordering::Release);
            }
        }
        self.connected_vrserver_pid = 0;
    }

    fn shutdown_inner(&mut self, quit_observed: bool) {
        if self.initialized {
            // Only mark `vrserver.exe` stale when SteamVR actually queued `VREvent_Quit`
            // (including when an overlay IPC error triggers `shutdown()` during SteamVR
            // teardown before `poll_runtime_events` runs). Transient overlay errors while
            // `vrserver.exe` is healthy must remain free to reconnect.
            if quit_observed || self.drain_quit_event() {
                self.mark_connected_vrserver_stale();
            }
            if !self.overlay.is_null() {
                // SAFETY: Destroy owned overlays before `VR_ShutdownInternal`.
                // Never call `DestroyOverlay` on `thumbnail_handle` — OpenVR owns it
                // and destroys it automatically alongside `dashboard_handle`.
                unsafe {
                    let ov = &*self.overlay;
                    for &slot in &self.dash_slots {
                        if slot != 0 {
                            if let Some(hide_fn) = ov.HideOverlay {
                                let _ = hide_fn(slot);
                            }
                            if let Some(clear_fn) = ov.ClearOverlayTexture {
                                let _ = clear_fn(slot);
                            }
                            if let Some(destroy_fn) = ov.DestroyOverlay {
                                let _ = destroy_fn(slot);
                            }
                        }
                    }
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
        self.dash_slots = [0, 0];
        self.dash_front = 0;
        self.dash_front_visible = false;
        self.dash_pending_slot = None;
        self.dash_pending_loaded = false;
        self.dash_pending_loaded_at = None;
        self.dash_swap_wake_at = None;
        self.dash_pending_timed_out = false;
        self.dash_pending_at = None;
        self.dash_anchor_seeded = false;
        self.dash_direct_texture_live = false;
        self.dash_slots_dirty = false;
        self.dash_needs_repaint = false;
        self.dash_pingpong_failed = false;
        self.dash_logged_direct_fallback = false;
        self.dash_consecutive_timeouts = 0;
        self.dash_transform_fail_count = 0;
        self.dash_anchor_fail_count = 0;
        self.dash_coord_space = None;
        self.dash_flip_z = None;
        self.dash_slot_mat = [None, None];
        self.dash_slot_width = [0.0, 0.0];
        self.dash_queued_dims = None;
        self.dash_queued_rgba.clear();
        self.dash_queued_rgba.shrink_to_fit();
        self.hmd_eye_width = 0;
        self.hmd_tan_span_x = 0.0;
        self.hmd_frame_period_s = DEFAULT_HMD_FRAME_PERIOD_S;
        self.connected_vrserver_pid = 0;
        self.close_requested = false;
        self.overlay = std::ptr::null_mut();
        self.system = std::ptr::null_mut();
        self.applications = std::ptr::null_mut();
        self.visible = false;
        self.initialized = false;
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
        if exe_clean.starts_with(r"\\") {
            return Err(VrError::OverlayError(
                "refusing automatic SteamVR manifest registration from UNC network path".into(),
            ));
        }
        let exe_json = json_escape(&exe_clean);
        let contents = format!(
            "{{\n  \"source\": \"builtin\",\n  \"applications\": [\n    {{\n      \"app_key\": \"nexavr.notifications.overlay\",\n      \"launch_type\": \"binary\",\n      \"binary_path_windows\": \"{exe_json}\",\n      \"is_dashboard_overlay\": true,\n      \"strings\": {{\n        \"en_us\": {{\n          \"name\": \"Notipop-VR\",\n          \"description\": \"Notipop-VR — Lightweight OS notification forwarder powered by NexaEngine Embedded\"\n        }}\n      }}\n    }}\n  ]\n}}\n"
        );
        // Skip disk write when the manifest on disk already matches verbatim.
        if std::fs::read_to_string(&manifest_path).ok().as_deref() != Some(contents.as_str()) {
            use std::sync::atomic::{AtomicU64, Ordering};
            static MANIFEST_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = MANIFEST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = manifest_dir.join(format!(
                "vr-notifications.vrmanifest.{}.{seq}.tmp",
                std::process::id()
            ));
            let write_res = (|| -> std::io::Result<()> {
                use std::io::Write as _;
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp_path)?;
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
            let mut raw_eye_w: u32 = 0;
            let mut raw_eye_h: u32 = 0;
            if let Some(rt_fn) = sys_tbl.GetRecommendedRenderTargetSize {
                rt_fn(&mut raw_eye_w, &mut raw_eye_h);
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

            // Query SteamVR's global `supersampleScale`, `supersampleManualOverride`, and
            // `overlayRenderQuality_2` so Auto PPD targets the 100% overlay compositor width
            // instead of shrinking when the user runs games at low global supersampling (e.g. 20%).
            let mut supersample_scale: Option<f32> = None;
            let mut supersample_manual_override: Option<bool> = None;
            let mut overlay_quality: Option<i32> = None;
            if let Ok(settings_ptr) =
                Self::fetch_fn_table::<sys::VR_IVRSettings_FnTable>(sys::IVRSettings_Version)
                && !settings_ptr.is_null()
            {
                let settings = &*settings_ptr;
                let section = sys::k_pch_SteamVR_Section.as_ptr() as *mut c_char;
                if let Some(get_f) = settings.GetFloat {
                    let mut err = sys::EVRSettingsError_VRSettingsError_None;
                    let ss = get_f(
                        section,
                        sys::k_pch_SteamVR_SupersampleScale_Float.as_ptr() as *mut c_char,
                        &mut err,
                    );
                    if err == sys::EVRSettingsError_VRSettingsError_None {
                        supersample_scale = Some(ss);
                    }
                }
                if let Some(get_b) = settings.GetBool {
                    let mut err = sys::EVRSettingsError_VRSettingsError_None;
                    let manual = get_b(
                        section,
                        sys::k_pch_SteamVR_SupersampleManualOverride_Bool.as_ptr() as *mut c_char,
                        &mut err,
                    );
                    if err == sys::EVRSettingsError_VRSettingsError_None {
                        supersample_manual_override = Some(manual);
                    }
                }
                if let Some(get_i) = settings.GetInt32 {
                    let mut err = sys::EVRSettingsError_VRSettingsError_None;
                    let q = get_i(
                        section,
                        sys::k_pch_SteamVR_OverlayRenderQuality.as_ptr() as *mut c_char,
                        &mut err,
                    );
                    if err == sys::EVRSettingsError_VRSettingsError_None {
                        overlay_quality = Some(q);
                    }
                }
            }

            let mut display_hz: f32 = 90.0;
            if let Some(get_prop_f) = sys_tbl.GetFloatTrackedDeviceProperty {
                let mut err = sys::ETrackedPropertyError_TrackedProp_Success;
                let hz = get_prop_f(
                    sys::k_unTrackedDeviceIndex_Hmd,
                    sys::ETrackedDeviceProperty_Prop_DisplayFrequency_Float,
                    &mut err,
                );
                if err == sys::ETrackedPropertyError_TrackedProp_Success
                    && hz.is_finite()
                    && (30.0..=240.0).contains(&hz)
                {
                    display_hz = hz;
                }
            }
            self.hmd_frame_period_s = 1.0 / display_hz;

            let eff_eye_w = normalize_overlay_eye_width(
                raw_eye_w,
                supersample_scale,
                supersample_manual_override,
            );
            if eff_eye_w > 0 && span_x.is_finite() && span_x > 0.1 {
                self.hmd_eye_width = eff_eye_w;
                self.hmd_tan_span_x = span_x;
                dash_trace!(
                    "hmd metrics raw_eye={}x{} hz={:.1} ss={:?} manual={:?} overlay_q={:?} eff_eye_w={} tan_x={:.3}",
                    raw_eye_w,
                    raw_eye_h,
                    display_hz,
                    supersample_scale,
                    supersample_manual_override,
                    overlay_quality,
                    eff_eye_w,
                    span_x
                );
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
        let vrserver_pid = Self::fresh_vrserver_available().map_err(VrError::RuntimeNotRunning)?;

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
        self.connected_vrserver_pid = vrserver_pid;
        // We attached to a fresh `vrserver.exe`; clear any prior session's stale PID so
        // future Windows PID reuse cannot falsely block reconnect.
        #[cfg(target_os = "windows")]
        STALE_VRSERVER_PID.store(0, std::sync::atomic::Ordering::Release);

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
        if self.drain_quit_event() {
            self.shutdown_inner(true);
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
                let base_w = if config.physical_width_meters.is_finite() {
                    config.physical_width_meters.clamp(0.10, 2.0)
                } else {
                    OverlayConfig::default().physical_width_meters
                };
                let err = width_fn(self.handle, base_w);
                if err != sys::EVROverlayError_VROverlayError_None {
                    return Err(VrError::OverlayError(format!(
                        "SetOverlayWidthInMeters failed (code {err})"
                    )));
                }
                self.base_width_meters = base_w;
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

    fn set_width_scale(&mut self, scale: f32) -> Result<(), VrError> {
        if !self.is_connected() {
            return Err(VrError::RuntimeNotRunning("SteamVR not connected".into()));
        }
        let s = if scale.is_finite() {
            scale.clamp(0.1, 2.0)
        } else {
            1.0
        };
        let width = (self.base_width_meters * s).clamp(0.05, 4.0);
        // SAFETY: `self.overlay` and `self.handle` are valid while connected.
        let err = unsafe {
            let ov = &*self.overlay;
            let width_fn = ov.SetOverlayWidthInMeters.ok_or_else(|| {
                VrError::OverlayError(
                    "IVROverlay::SetOverlayWidthInMeters missing in fn table".into(),
                )
            })?;
            width_fn(self.handle, width)
        };
        if err != sys::EVROverlayError_VROverlayError_None {
            return Err(VrError::OverlayError(format!(
                "SetOverlayWidthInMeters failed (code {err})"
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
        let mut hidden_seen = false;
        let pingpong_live = self.pingpong_active() && self.dash_front_visible;

        // 1. Always poll `dashboard_handle` first for `Shown`/`Hidden` (and mouse events when
        //    operating in direct mode before ping-pong takes over).
        // SAFETY: `self.overlay` and `self.dashboard_handle` are valid while connected.
        unsafe {
            let ov = &*self.overlay;
            if let Some(poll_fn) = ov.PollNextOverlayEvent {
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
                            hidden_seen = true;
                            out.push(DashboardEvent::Hidden);
                            break;
                        }
                        t if t == sys::EVREventType_VREvent_OverlayClosed as u32 => {
                            self.close_requested = true;
                            hidden_seen = true;
                            out.push(DashboardEvent::Hidden);
                            break;
                        }
                        t if !pingpong_live
                            && t == sys::EVREventType_VREvent_MouseMove as u32 =>
                        {
                            let m = event.data.mouse;
                            out.push(DashboardEvent::PointerMove {
                                x: m.x,
                                y: DASHBOARD_PIXEL_H - m.y,
                            });
                        }
                        t if !pingpong_live
                            && t == sys::EVREventType_VREvent_MouseButtonDown as u32 =>
                        {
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
                        t if !pingpong_live
                            && t == sys::EVREventType_VREvent_FocusLeave as u32 =>
                        {
                            out.push(DashboardEvent::PointerLeave);
                        }
                        _ => {}
                    }
                }
            }
        }

        if hidden_seen || !self.pingpong_active() {
            return;
        }

        // 2. Poll direct laser/mouse events from the visible interactive front slot (zero
        //    parallax) BEFORE Step 3 runs any swap, so any pre-swap `MouseButtonUp` is
        //    delivered cleanly before `old_front` switches to `InputMethod_None`.
        if self.dash_front_visible {
            let front_handle = self.dash_slots[self.dash_front];
            // SAFETY: `self.overlay` and `front_handle` are valid while connected.
            unsafe {
                let ov = &*self.overlay;
                if let Some(poll_fn) = ov.PollNextOverlayEvent {
                    let mut event = std::mem::zeroed::<sys::VREvent_t>();
                    let event_size = std::mem::size_of::<sys::VREvent_t>() as u32;
                    let left_btn = sys::EVRMouseButton_VRMouseButton_Left as u32;
                    for _ in 0..64 {
                        if !poll_fn(front_handle, &mut event, event_size) {
                            break;
                        }
                        match event.eventType {
                            t if t == sys::EVREventType_VREvent_OverlayClosed as u32 => {
                                self.close_requested = true;
                                hidden_seen = true;
                                out.push(DashboardEvent::Hidden);
                                break;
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
        }

        // 3. Commit any finished `VREvent_ImageLoaded` swap and track live dashboard movement.
        if hidden_seen {
            return;
        }
        let prefetched_pose = self.poll_dashboard_pingpong_slots();
        if self.pingpong_active() && self.dash_front_visible {
            let pose = prefetched_pose.or_else(|| self.query_anchor_pose());
            if let Some(pose) = pose {
                let front_ok = self.sync_dash_slot_transform(
                    self.dash_front,
                    Some(pose),
                    DASHBOARD_Z_FRONT_METERS,
                );
                if !front_ok {
                    self.dash_transform_fail_count =
                        self.dash_transform_fail_count.saturating_add(1);
                    if self.dash_transform_fail_count >= DASHBOARD_MAX_TRANSFORM_FAILS {
                        dash_trace!(
                            "fallback: live transform tracking failed {}x",
                            self.dash_transform_fail_count
                        );
                        self.fallback_from_active_pingpong();
                    }
                } else if self.dash_pending_slot.is_none() {
                    self.dash_transform_fail_count = 0;
                }
            }
        }
    }

    fn dashboard_swap_due_at(&self) -> Option<std::time::Instant> {
        self.is_connected()
            .then_some(self.dash_swap_wake_at)
            .flatten()
    }

    fn take_dashboard_repaint_needed(&mut self) -> bool {
        std::mem::take(&mut self.dash_needs_repaint)
    }

    fn take_close_requested(&mut self) -> bool {
        std::mem::take(&mut self.close_requested)
    }

    fn prefers_premultiplied_overlay_alpha(&self) -> bool {
        true
    }

    fn dashboard_uses_premultiplied_alpha(&self) -> bool {
        true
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

        // SAFETY: `self.overlay` is valid while `self.is_connected()`.
        let set_raw_fn = unsafe { (*self.overlay).SetOverlayRaw }.ok_or_else(|| {
            VrError::OverlayError("IVROverlay::SetOverlayRaw missing in fn table".into())
        })?;

        let aspect_matches_anchor = (width as u64) * (DASHBOARD_ANCHOR_H as u64)
            == (height as u64) * (DASHBOARD_ANCHOR_W as u64);

        let mut anchor_pose: Option<DashAnchorPose> = None;
        if self.pingpong_active() && aspect_matches_anchor {
            if !self.dash_anchor_seeded
                && !self.dash_direct_texture_live
                && !self.seed_dashboard_anchor_hit_target()
            {
                dash_trace!("fallback: initial seed_dashboard_anchor_hit_target failed");
                self.dash_pingpong_failed = true;
            }
            if self.pingpong_active() {
                anchor_pose = self.query_anchor_pose();
            }
        }
        if self.pingpong_active()
            && aspect_matches_anchor
            && let Some(anchor_pose) = anchor_pose
        {
            self.dash_anchor_fail_count = 0;
            if self.dash_pending_slot.is_some() {
                self.dash_queued_rgba.clear();
                self.dash_queued_rgba.extend_from_slice(rgba);
                self.dash_queued_dims = Some((width, height));
                dash_trace!(
                    "coalesce frame {}x{} (pending={:?})",
                    width,
                    height,
                    self.dash_pending_slot
                );
                return Ok(());
            }
            let back = if self.dash_front_visible {
                1 - self.dash_front
            } else {
                self.dash_front
            };
            if self
                .begin_dash_slot_upload(back, width, height, rgba)
                .is_ok()
            {
                let _ = self.sync_dash_slot_transform(
                    back,
                    Some(anchor_pose),
                    DASHBOARD_Z_FRONT_METERS,
                );
                return Ok(());
            }
            dash_trace!("fallback: begin_dash_slot_upload failed slot={}", back);
            self.dash_pingpong_failed = true;
        } else if self.pingpong_active() && aspect_matches_anchor && anchor_pose.is_none() {
            self.dash_anchor_fail_count = self.dash_anchor_fail_count.saturating_add(1);
            if self.dash_anchor_fail_count < DASHBOARD_MAX_TRANSFORM_FAILS
                && self.dash_front_visible
            {
                // Transient pose miss while ping-pong is already healthy on screen: coalesce the
                // newest frame instead of tearing down active slots and resetting timeout state.
                self.dash_queued_rgba.clear();
                self.dash_queued_rgba.extend_from_slice(rgba);
                self.dash_queued_dims = Some((width, height));
                dash_trace!(
                    "defer frame {}x{} on transient anchor miss ({}/{})",
                    width,
                    height,
                    self.dash_anchor_fail_count,
                    DASHBOARD_MAX_TRANSFORM_FAILS
                );
                return Ok(());
            }
            if self.dash_anchor_fail_count >= DASHBOARD_MAX_TRANSFORM_FAILS {
                dash_trace!(
                    "fallback: anchor pose unavailable {}x; latching direct mode",
                    self.dash_anchor_fail_count
                );
                self.dash_pingpong_failed = true;
            }
        }

        if !self.dash_logged_direct_fallback {
            self.dash_logged_direct_fallback = true;
            dash_trace!(
                "direct submit fallback (pingpong_active={} aspect_ok={} anchor_ok={})",
                self.pingpong_active(),
                aspect_matches_anchor,
                anchor_pose.is_some()
            );
        }
        self.hide_pingpong_slots_for_fallback();
        // SAFETY: `rgba` matches `width * height * 4` and OpenVR reads synchronously.
        let err = unsafe {
            set_raw_fn(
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
        self.dash_direct_texture_live = true;
        self.dash_anchor_seeded = false;
        self.dash_coord_space = None;
        Ok(())
    }

    fn clear_dashboard_texture(&mut self) {
        if !self.is_connected() || self.dashboard_handle == 0 {
            return;
        }
        // SAFETY: `self.overlay` and overlay handles are valid while connected.
        unsafe {
            let ov = &*self.overlay;
            for &slot in &self.dash_slots {
                if slot != 0 {
                    if let Some(input_fn) = ov.SetOverlayInputMethod {
                        let _ = input_fn(slot, sys::VROverlayInputMethod_None);
                    }
                    if let Some(hide_fn) = ov.HideOverlay {
                        let _ = hide_fn(slot);
                    }
                    if let Some(clear_fn) = ov.ClearOverlayTexture {
                        let _ = clear_fn(slot);
                    }
                    drain_overlay_events(ov, slot);
                }
            }
            if let Some(input_fn) = ov.SetOverlayInputMethod {
                let _ = input_fn(self.dashboard_handle, sys::VROverlayInputMethod_Mouse);
            }
            if let Some(clear_fn) = ov.ClearOverlayTexture {
                let _ = clear_fn(self.dashboard_handle);
            }
        }
        self.dash_front = 0;
        self.dash_front_visible = false;
        self.dash_pending_slot = None;
        self.dash_pending_loaded = false;
        self.dash_pending_loaded_at = None;
        self.dash_swap_wake_at = None;
        self.dash_pending_timed_out = false;
        self.dash_pending_at = None;
        self.dash_anchor_seeded = false;
        self.dash_direct_texture_live = false;
        self.dash_slots_dirty = false;
        self.dash_needs_repaint = false;
        self.dash_logged_direct_fallback = false;
        self.dash_consecutive_timeouts = 0;
        self.dash_transform_fail_count = 0;
        self.dash_anchor_fail_count = 0;
        self.dash_coord_space = None;
        self.dash_flip_z = None;
        self.dash_slot_mat = [None, None];
        self.dash_slot_width = [0.0, 0.0];
        self.dash_queued_dims = None;
        self.dash_queued_rgba.clear();
        self.dash_queued_rgba.shrink_to_fit();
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
        self.shutdown_inner(false);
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
                    sys::VROverlayFlags_IsPremultiplied,
                    true,
                );
                let _ = flag_fn(
                    dash_handle,
                    sys::VROverlayFlags_EnableClickStabilization,
                    true,
                );
                let cb_err = flag_fn(
                    dash_handle,
                    sys::VROverlayFlags_EnableControlBar,
                    true,
                );
                let close_err = flag_fn(
                    dash_handle,
                    sys::VROverlayFlags_EnableControlBarClose,
                    true,
                );
                if cb_err != sys::EVROverlayError_VROverlayError_None
                    || close_err != sys::EVROverlayError_VROverlayError_None
                {
                    dash_trace!(
                        "dashboard control-bar flags failed bar={} close={}",
                        cb_err,
                        close_err
                    );
                }
            }

            if thumb_handle != 0
                && let Some(set_raw) = ov.SetOverlayRaw
            {
                if let Some(flag_fn) = ov.SetOverlayFlag {
                    let _ = flag_fn(thumb_handle, sys::VROverlayFlags_IsPremultiplied, true);
                }
                let icon = crate::vr::build_dashboard_thumbnail_rgba8_with_alpha(true);
                let _ = set_raw(thumb_handle, icon.as_ptr() as *mut c_void, 128, 128, 4);
                // `icon` (64 KiB) drops immediately here; OpenVR owns its copy.
            }

            // Create two Z-separated, curve-cleared interactive ping-pong slots so `SetOverlayRaw`
            // never updates the currently displayed overlay and the two slots never Z-fight.
            self.init_dashboard_pingpong_slots();
        }
    }

    #[inline]
    fn pingpong_active(&self) -> bool {
        !self.dash_pingpong_failed && self.dash_slots[0] != 0 && self.dash_slots[1] != 0
    }

    fn init_dashboard_pingpong_slots(&mut self) {
        if self.overlay.is_null() {
            return;
        }
        let keys = [DASHBOARD_BUF0_KEY, DASHBOARD_BUF1_KEY];
        // SAFETY: `self.overlay` is valid while initialized; static C strings are valid.
        unsafe {
            let ov = &*self.overlay;
            let Some(create_fn) = ov.CreateOverlay else {
                self.dash_pingpong_failed = true;
                return;
            };
            for (idx, key) in keys.iter().enumerate() {
                let mut h: sys::VROverlayHandle_t = 0;
                let err = create_fn(
                    key.as_ptr() as *mut c_char,
                    DASHBOARD_NAME.as_ptr() as *mut c_char,
                    &mut h,
                );
                if err != sys::EVROverlayError_VROverlayError_None || h == 0 {
                    for s in &mut self.dash_slots {
                        if *s != 0 {
                            if let Some(destroy_fn) = ov.DestroyOverlay {
                                let _ = destroy_fn(*s);
                            }
                            *s = 0;
                        }
                    }
                    self.dash_pingpong_failed = true;
                    return;
                }
                let ok_none = sys::EVROverlayError_VROverlayError_None;
                let setup_ok = ov.SetOverlayAlpha.is_some_and(|f| f(h, 1.0) == ok_none)
                    && ov
                        .SetOverlayWidthInMeters
                        .is_some_and(|f| f(h, DASHBOARD_WIDTH_METERS) == ok_none)
                    && ov
                        .SetOverlayCurvature
                        .is_some_and(|f| f(h, DASHBOARD_SLOT_CURVATURE) == ok_none)
                    && ov
                        .SetOverlayInputMethod
                        .is_some_and(|f| f(h, sys::VROverlayInputMethod_None) == ok_none)
                    && ov.SetOverlayMouseScale.is_some_and(|f| {
                        let mut scale = sys::HmdVector2_t {
                            v: [DASHBOARD_PIXEL_W, DASHBOARD_PIXEL_H],
                        };
                        f(h, &mut scale) == ok_none
                    })
                    && ov
                        .SetOverlayTextureColorSpace
                        .is_some_and(|f| f(h, sys::EColorSpace_ColorSpace_Gamma) == ok_none)
                    && ov.SetOverlayFlag.is_some_and(|f| {
                        f(h, sys::VROverlayFlags_IsPremultiplied, true) == ok_none
                            && f(h, sys::VROverlayFlags_VisibleInDashboard, true) == ok_none
                            && f(h, sys::VROverlayFlags_MakeOverlaysInteractiveIfVisible, true)
                                == ok_none
                            && f(h, sys::VROverlayFlags_EnableClickStabilization, true) == ok_none
                    })
                    && ov.HideOverlay.is_some_and(|f| f(h) == ok_none);
                if !setup_ok {
                    if let Some(destroy_fn) = ov.DestroyOverlay {
                        let _ = destroy_fn(h);
                    }
                    for s in &mut self.dash_slots {
                        if *s != 0 {
                            if let Some(destroy_fn) = ov.DestroyOverlay {
                                let _ = destroy_fn(*s);
                            }
                            *s = 0;
                        }
                    }
                    dash_trace!("pingpong init setup failed at slot={}", idx);
                    self.dash_pingpong_failed = true;
                    return;
                }
                self.dash_slots[idx] = h;
            }
            dash_trace!(
                "pingpong init ok slots=[{}, {}] z_front={:.3} z_back={:.3} curve={:.2}",
                self.dash_slots[0],
                self.dash_slots[1],
                DASHBOARD_Z_FRONT_METERS,
                DASHBOARD_Z_BACK_METERS,
                DASHBOARD_SLOT_CURVATURE
            );
        }
    }

    fn seed_dashboard_anchor_hit_target(&mut self) -> bool {
        if self.overlay.is_null() || self.dashboard_handle == 0 {
            return false;
        }
        // SAFETY: `self.overlay`, `self.dashboard_handle`, and static 64x45 buffer are valid.
        let err = unsafe {
            let ov = &*self.overlay;
            let Some(set_raw) = ov.SetOverlayRaw else {
                return false;
            };
            set_raw(
                self.dashboard_handle,
                DASHBOARD_ANCHOR_HIT_RGBA.as_ptr() as *mut c_void,
                DASHBOARD_ANCHOR_W as u32,
                DASHBOARD_ANCHOR_H as u32,
                4,
            )
        };
        if err == sys::EVROverlayError_VROverlayError_None {
            self.dash_anchor_seeded = true;
            self.dash_direct_texture_live = false;
            self.dash_coord_space = None;
            true
        } else {
            dash_trace!("seed_dashboard_anchor_hit_target failed err={}", err);
            false
        }
    }

    fn fallback_from_active_pingpong(&mut self) {
        let flushed = if let Some((qw, qh)) = self.dash_queued_dims.take() {
            let buf = std::mem::take(&mut self.dash_queued_rgba);
            let expected = (qw as usize)
                .checked_mul(qh as usize)
                .and_then(|n| n.checked_mul(4));
            let ok = expected == Some(buf.len())
                && !self.overlay.is_null()
                && self.dashboard_handle != 0
                // SAFETY: `self.overlay` and `self.dashboard_handle` are valid while connected
                // and `buf.len() == qw * qh * 4` was just verified above.
                && unsafe {
                    (*self.overlay).SetOverlayRaw.is_some_and(|set_raw| {
                        set_raw(
                            self.dashboard_handle,
                            buf.as_ptr() as *mut c_void,
                            qw,
                            qh,
                            4,
                        ) == sys::EVROverlayError_VROverlayError_None
                    })
                };
            self.dash_queued_rgba = buf;
            if ok {
                self.dash_direct_texture_live = true;
            }
            ok
        } else {
            false
        };
        self.dash_pingpong_failed = true;
        self.hide_pingpong_slots_for_fallback();
        if !flushed {
            self.dash_needs_repaint = true;
        }
    }

    fn hide_pingpong_slots_for_fallback(&mut self) {
        if !self.overlay.is_null() {
            // SAFETY: `self.overlay` and handles are valid while connected.
            unsafe {
                let ov = &*self.overlay;
                if self.dash_slots_dirty {
                    for &slot in &self.dash_slots {
                        if slot != 0 {
                            if let Some(input_fn) = ov.SetOverlayInputMethod {
                                let _ = input_fn(slot, sys::VROverlayInputMethod_None);
                            }
                            if let Some(hide_fn) = ov.HideOverlay {
                                let _ = hide_fn(slot);
                            }
                            if let Some(clear_fn) = ov.ClearOverlayTexture {
                                let _ = clear_fn(slot);
                            }
                            drain_overlay_events(ov, slot);
                        }
                    }
                }
                if self.dashboard_handle != 0
                    && let Some(input_fn) = ov.SetOverlayInputMethod
                {
                    let _ = input_fn(self.dashboard_handle, sys::VROverlayInputMethod_Mouse);
                }
            }
        }
        self.dash_front = 0;
        self.dash_front_visible = false;
        self.dash_pending_slot = None;
        self.dash_pending_loaded = false;
        self.dash_pending_loaded_at = None;
        self.dash_swap_wake_at = None;
        self.dash_pending_timed_out = false;
        self.dash_pending_at = None;
        self.dash_anchor_seeded = false;
        self.dash_slots_dirty = false;
        self.dash_consecutive_timeouts = 0;
        self.dash_transform_fail_count = 0;
        self.dash_coord_space = None;
        self.dash_flip_z = None;
        self.dash_slot_mat = [None, None];
        self.dash_slot_width = [0.0, 0.0];
        self.dash_queued_dims = None;
        self.dash_queued_rgba.clear();
        self.dash_queued_rgba.shrink_to_fit();
    }

    fn begin_dash_slot_upload(
        &mut self,
        slot_idx: usize,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), VrError> {
        let slot = self.dash_slots[slot_idx];
        // SAFETY: `self.overlay` and `slot` are valid while connected; `rgba` matches `w*h*4`.
        let err = unsafe {
            let ov = &*self.overlay;
            drain_overlay_events(ov, slot);
            let set_raw = ov.SetOverlayRaw.ok_or_else(|| {
                VrError::OverlayError("IVROverlay::SetOverlayRaw missing in fn table".into())
            })?;
            set_raw(slot, rgba.as_ptr() as *mut c_void, width, height, 4)
        };
        if err != sys::EVROverlayError_VROverlayError_None {
            return Err(VrError::OverlayError(format!(
                "SetOverlayRaw(dashboard slot {slot_idx}) failed (code {err})"
            )));
        }
        self.dash_pending_slot = Some(slot_idx);
        self.dash_pending_loaded = false;
        self.dash_pending_loaded_at = None;
        self.dash_swap_wake_at = None;
        self.dash_pending_timed_out = false;
        self.dash_pending_at = Some(std::time::Instant::now());
        self.dash_slots_dirty = true;
        dash_trace!("upload slot={} {}x{}", slot_idx, width, height);
        Ok(())
    }

    fn query_vsync_swap_phase(&self) -> VsyncSwapPhase {
        if self.system.is_null() {
            return VsyncSwapPhase::Ready;
        }
        // SAFETY: `self.system` is non-null while OpenVR is initialized.
        unsafe {
            let sys_tbl = &*self.system;
            let Some(get_vsync) = sys_tbl.GetTimeSinceLastVsync else {
                return VsyncSwapPhase::Ready;
            };
            let mut secs_since_vsync: f32 = 0.0;
            let mut frame_counter: u64 = 0;
            if !get_vsync(&mut secs_since_vsync, &mut frame_counter) {
                return VsyncSwapPhase::Ready;
            }
            vsync_swap_phase(secs_since_vsync, self.hmd_frame_period_s)
        }
    }

    fn poll_dashboard_pingpong_slots(&mut self) -> Option<DashAnchorPose> {
        let mut cached_pose: Option<DashAnchorPose> = None;

        // Launch any coalesced or transient-pose-deferred frame once no upload is in flight.
        if self.dash_pending_slot.is_none() && self.dash_queued_dims.is_some() {
            let pose = cached_pose.or_else(|| self.query_anchor_pose());
            if let Some(pose) = pose {
                cached_pose = Some(pose);
                self.dash_anchor_fail_count = 0;
                if let Some((qw, qh)) = self.dash_queued_dims.take() {
                    let target_slot = if self.dash_front_visible {
                        1 - self.dash_front
                    } else {
                        self.dash_front
                    };
                    let mut buf = std::mem::take(&mut self.dash_queued_rgba);
                    if self.begin_dash_slot_upload(target_slot, qw, qh, &buf).is_err() {
                        self.dash_queued_dims = Some((qw, qh));
                        self.dash_queued_rgba = buf;
                        self.fallback_from_active_pingpong();
                        return None;
                    }
                    buf.clear();
                    self.dash_queued_rgba = buf;
                    let _ = self.sync_dash_slot_transform(
                        target_slot,
                        Some(pose),
                        DASHBOARD_Z_FRONT_METERS,
                    );
                }
            } else {
                self.dash_anchor_fail_count = self.dash_anchor_fail_count.saturating_add(1);
                if self.dash_anchor_fail_count >= DASHBOARD_MAX_TRANSFORM_FAILS {
                    dash_trace!(
                        "fallback: deferred frame anchor pose unavailable {}x",
                        self.dash_anchor_fail_count
                    );
                    self.fallback_from_active_pingpong();
                }
                return None;
            }
        }

        let Some(pending) = self.dash_pending_slot else {
            return cached_pose;
        };
        let slot = self.dash_slots[pending];
        let mut failed = false;
        // SAFETY: `self.overlay` and `slot` are valid while connected.
        unsafe {
            let ov = &*self.overlay;
            if let Some(poll_fn) = ov.PollNextOverlayEvent {
                let mut event = std::mem::zeroed::<sys::VREvent_t>();
                let event_size = std::mem::size_of::<sys::VREvent_t>() as u32;
                for _ in 0..64 {
                    if !poll_fn(slot, &mut event, event_size) {
                        break;
                    }
                    if event.eventType == sys::EVREventType_VREvent_ImageLoaded as u32 {
                        if !self.dash_pending_loaded {
                            self.dash_pending_loaded = true;
                            self.dash_pending_loaded_at = Some(std::time::Instant::now());
                        }
                        self.dash_consecutive_timeouts = 0;
                        dash_trace!(
                            "ImageLoaded slot={} dt={:.1}ms",
                            pending,
                            self.dash_pending_at
                                .map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0)
                        );
                    } else if event.eventType == sys::EVREventType_VREvent_ImageFailed as u32 {
                        dash_trace!("ImageFailed slot={}", pending);
                        failed = true;
                    }
                }
            }
        }

        if failed {
            dash_trace!("fallback: ImageFailed");
            self.fallback_from_active_pingpong();
            return None;
        }
        let timed_out = self
            .dash_pending_at
            .is_some_and(|at| at.elapsed() >= DASHBOARD_SWAP_TIMEOUT);
        if !self.dash_pending_loaded && !timed_out {
            return cached_pose;
        }
        if !self.dash_pending_loaded && timed_out && !self.dash_pending_timed_out {
            self.dash_pending_timed_out = true;
            self.dash_consecutive_timeouts = self.dash_consecutive_timeouts.saturating_add(1);
            dash_trace!("timeout slot={} count={}", pending, self.dash_consecutive_timeouts);
            if self.dash_consecutive_timeouts >= DASHBOARD_MAX_CONSECUTIVE_TIMEOUTS {
                eprintln!(
                    "warning: SteamVR did not emit VREvent_ImageLoaded for dashboard ping-pong slots; falling back to direct SetOverlayRaw"
                );
                self.fallback_from_active_pingpong();
                return None;
            }
        }

        // Stage hidden `new_front` pose BEFORE checking the post-vsync phase so the critical
        // window only pays `old_front` Z-back + sort + `ShowOverlay(new)` + `HideOverlay(old)`.
        let Some(pose) = cached_pose.or_else(|| self.query_anchor_pose()) else {
            self.dash_swap_wake_at = None;
            self.dash_transform_fail_count = self.dash_transform_fail_count.saturating_add(1);
            if self.dash_transform_fail_count >= DASHBOARD_MAX_TRANSFORM_FAILS {
                dash_trace!("fallback: anchor pose failed {}x", self.dash_transform_fail_count);
                self.fallback_from_active_pingpong();
            }
            return None;
        };
        cached_pose = Some(pose);
        self.dash_slot_mat[pending] = None;
        if !self.sync_dash_slot_transform(pending, Some(pose), DASHBOARD_Z_FRONT_METERS) {
            self.dash_swap_wake_at = None;
            self.dash_transform_fail_count = self.dash_transform_fail_count.saturating_add(1);
            if self.dash_transform_fail_count >= DASHBOARD_MAX_TRANSFORM_FAILS {
                dash_trace!("fallback: transform sync failed {}x", self.dash_transform_fail_count);
                self.fallback_from_active_pingpong();
            }
            return cached_pose;
        }
        self.dash_transform_fail_count = 0;

        // Gate swapping behind the post-vsync safe window (capped at `DASHBOARD_VSYNC_WAIT_CAP`)
        // so `ShowOverlay(new_front)` and `HideOverlay(old_front)` land in the same compositor frame
        // — zero double-alpha bleed-through and zero white/blank frame.
        let old_front = self.dash_front;
        let had_old_front = self.dash_front_visible && old_front != pending;
        if had_old_front
            && self.dash_pending_loaded
            && self
                .dash_pending_loaded_at
                .is_none_or(|t| t.elapsed() < DASHBOARD_VSYNC_WAIT_CAP)
        {
            match self.query_vsync_swap_phase() {
                VsyncSwapPhase::Wait(d) => {
                    self.dash_swap_wake_at = Some(std::time::Instant::now() + d);
                    return cached_pose;
                }
                VsyncSwapPhase::Ready => {}
            }
        }
        self.dash_swap_wake_at = None;

        if had_old_front
            && !self.sync_dash_slot_transform(old_front, Some(pose), DASHBOARD_Z_BACK_METERS)
        {
            dash_trace!("fallback: old_front Z-back move failed slot={}", old_front);
            self.fallback_from_active_pingpong();
            return None;
        }
        // SAFETY: `self.overlay` and overlay handles are valid while connected.
        let swap_ok = unsafe {
            let ov = &*self.overlay;
            let sort_ok = ov.SetOverlaySortOrder.is_some_and(|sort_fn| {
                let new_ok =
                    sort_fn(slot, DASHBOARD_SORT_FRONT) == sys::EVROverlayError_VROverlayError_None;
                let old_ok = !had_old_front
                    || sort_fn(self.dash_slots[old_front], DASHBOARD_SORT_BACK)
                        == sys::EVROverlayError_VROverlayError_None;
                new_ok && old_ok
            });
            let show_ok = ov
                .ShowOverlay
                .is_some_and(|show_fn| show_fn(slot) == sys::EVROverlayError_VROverlayError_None);
            let hide_ok = !had_old_front
                || ov.HideOverlay.is_some_and(|hide_fn| {
                    hide_fn(self.dash_slots[old_front]) == sys::EVROverlayError_VROverlayError_None
                });
            let input_ok = ov.SetOverlayInputMethod.is_some_and(|input_fn| {
                let new_ok = input_fn(slot, sys::VROverlayInputMethod_Mouse)
                    == sys::EVROverlayError_VROverlayError_None;
                let old_ok = !had_old_front
                    || input_fn(self.dash_slots[old_front], sys::VROverlayInputMethod_None)
                        == sys::EVROverlayError_VROverlayError_None;
                let dash_ok = input_fn(self.dashboard_handle, sys::VROverlayInputMethod_None)
                    == sys::EVROverlayError_VROverlayError_None;
                new_ok && old_ok && dash_ok
            });
            // Drain any synthetic FocusLeave/MouseButtonUp synthesized on `old_front` when
            // switching it to `InputMethod_None` so active slider drags continue seamlessly.
            if had_old_front {
                drain_overlay_events(ov, self.dash_slots[old_front]);
            }
            sort_ok && show_ok && hide_ok && input_ok
        };
        if !swap_ok {
            dash_trace!("fallback: swap failed show={} old={}", pending, old_front);
            self.fallback_from_active_pingpong();
            return None;
        }
        let vsync_wait_ms = self
            .dash_pending_loaded_at
            .map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
        self.dash_front = pending;
        self.dash_front_visible = true;
        self.dash_pending_slot = None;
        self.dash_pending_loaded = false;
        self.dash_pending_loaded_at = None;
        self.dash_swap_wake_at = None;
        self.dash_pending_timed_out = false;
        self.dash_pending_at = None;
        if had_old_front {
            dash_trace!(
                "swap atomic show={} ({:+.1}mm) hide={} vsync_wait={:.1}ms",
                pending,
                DASHBOARD_Z_FRONT_METERS * 1000.0,
                old_front,
                vsync_wait_ms
            );
        } else {
            dash_trace!(
                "swap show={} ({:+.1}mm, initial)",
                pending,
                DASHBOARD_Z_FRONT_METERS * 1000.0
            );
        }

        if !self.dash_anchor_seeded && !self.seed_dashboard_anchor_hit_target() {
            dash_trace!("fallback: deferred seed_dashboard_anchor_hit_target failed");
            self.fallback_from_active_pingpong();
            return None;
        }
        cached_pose
    }

    fn query_anchor_pose(&mut self) -> Option<DashAnchorPose> {
        if self.overlay.is_null() || self.dashboard_handle == 0 {
            return None;
        }
        // SAFETY: `self.overlay` and `self.dashboard_handle` are valid while connected.
        unsafe {
            let ov = &*self.overlay;
            let Some(get_xf) = ov.GetTransformForOverlayCoordinates else {
                if !self.dash_logged_direct_fallback {
                    dash_trace!("query_anchor_pose: GetTransformForOverlayCoordinates missing");
                }
                return None;
            };

            let mut width = DASHBOARD_WIDTH_METERS;
            if let Some(get_w) = ov.GetOverlayWidthInMeters {
                let mut w = 0.0_f32;
                if get_w(self.dashboard_handle, &mut w)
                    == sys::EVROverlayError_VROverlayError_None
                    && w.is_finite()
                    && w > 0.1
                {
                    width = w;
                }
            }

            let space = match self.dash_coord_space {
                Some(s) => s,
                None => {
                    let mut m0 = sys::HmdMatrix34_t { m: [[0.0; 4]; 3] };
                    let mut m1 = sys::HmdMatrix34_t { m: [[0.0; 4]; 3] };
                    let e0 = get_xf(
                        self.dashboard_handle,
                        sys::ETrackingUniverseOrigin_TrackingUniverseStanding,
                        sys::HmdVector2_t { v: [0.0, 0.0] },
                        &mut m0,
                    );
                    let e1 = get_xf(
                        self.dashboard_handle,
                        sys::ETrackingUniverseOrigin_TrackingUniverseStanding,
                        sys::HmdVector2_t { v: [1.0, 0.0] },
                        &mut m1,
                    );
                    if e0 != sys::EVROverlayError_VROverlayError_None
                        || e1 != sys::EVROverlayError_VROverlayError_None
                    {
                        if !self.dash_logged_direct_fallback {
                            dash_trace!("query_anchor_pose calibration failed e0={} e1={}", e0, e1);
                        }
                        return None;
                    }
                    let col0_scale = vec3_len(m0.m[0][0], m0.m[1][0], m0.m[2][0]);
                    if !col0_scale.is_finite() || !(0.05..=10.0).contains(&col0_scale) {
                        if !self.dash_logged_direct_fallback {
                            dash_trace!(
                                "query_anchor_pose calibration degenerate col0_scale={:.4}",
                                col0_scale
                            );
                        }
                        return None;
                    }
                    let world_w = width * col0_scale;
                    let step = vec3_len(
                        m1.m[0][3] - m0.m[0][3],
                        m1.m[1][3] - m0.m[1][3],
                        m1.m[2][3] - m0.m[2][3],
                    );
                    let Some(detected) = classify_dash_coord_space(step, world_w) else {
                        if !self.dash_logged_direct_fallback {
                            dash_trace!(
                                "query_anchor_pose calibration step too small width={:.3} scale={:.4} step={:.6}",
                                width,
                                col0_scale,
                                step
                            );
                        }
                        return None;
                    };
                    self.dash_coord_space = Some(detected);
                    dash_trace!(
                        "calibrated coord_space={:?} raw_w={:.3} scale={:.4} world_w={:.3}",
                        detected,
                        width,
                        col0_scale,
                        world_w
                    );
                    detected
                }
            };

            let center = match space {
                DashCoordSpace::Normalized => sys::HmdVector2_t { v: [0.5, 0.5] },
                DashCoordSpace::Texture => sys::HmdVector2_t {
                    v: [
                        DASHBOARD_ANCHOR_W as f32 * 0.5,
                        DASHBOARD_ANCHOR_H as f32 * 0.5,
                    ],
                },
                DashCoordSpace::MouseScale => sys::HmdVector2_t {
                    v: [DASHBOARD_PIXEL_W * 0.5, DASHBOARD_PIXEL_H * 0.5],
                },
            };
            let mut mat = sys::HmdMatrix34_t { m: [[0.0; 4]; 3] };
            let err = get_xf(
                self.dashboard_handle,
                sys::ETrackingUniverseOrigin_TrackingUniverseStanding,
                center,
                &mut mat,
            );
            if err != sys::EVROverlayError_VROverlayError_None {
                if !self.dash_logged_direct_fallback {
                    dash_trace!("query_anchor_pose center failed err={}", err);
                }
                return None;
            }

            let flip_z = match self.dash_flip_z {
                Some(f) => f,
                None => {
                    let mut detected = false;
                    if !self.system.is_null()
                        && let Some(pose_fn) = (*self.system).GetDeviceToAbsoluteTrackingPose
                    {
                        let mut pose = std::mem::zeroed::<sys::TrackedDevicePose_t>();
                        pose_fn(
                            sys::ETrackingUniverseOrigin_TrackingUniverseStanding,
                            0.0,
                            &mut pose,
                            1,
                        );
                        if pose.bPoseIsValid {
                            let h = pose.mDeviceToAbsoluteTracking.m;
                            let to_hmd = [
                                h[0][3] - mat.m[0][3],
                                h[1][3] - mat.m[1][3],
                                h[2][3] - mat.m[2][3],
                            ];
                            let z_axis = [mat.m[0][2], mat.m[1][2], mat.m[2][2]];
                            let z_norm = vec3_len(z_axis[0], z_axis[1], z_axis[2]);
                            let hmd_dist = vec3_len(to_hmd[0], to_hmd[1], to_hmd[2]);
                            let dot = vec3_dot(z_axis, to_hmd);
                            detected = dot < 0.0;
                            if z_norm > 1e-4
                                && hmd_dist > 1e-4
                                && dot.abs() > 0.1 * z_norm * hmd_dist
                            {
                                self.dash_flip_z = Some(detected);
                                dash_trace!("detected flip_z={} dot={:.3}", detected, dot);
                            }
                        }
                    }
                    detected
                }
            };

            let Some(pose) = extract_anchor_pose(mat.m, width, flip_z) else {
                if !self.dash_logged_direct_fallback {
                    dash_trace!(
                        "query_anchor_pose degenerate basis x={:.4} y={:.4} z={:.4}",
                        vec3_len(mat.m[0][0], mat.m[1][0], mat.m[2][0]),
                        vec3_len(mat.m[0][1], mat.m[1][1], mat.m[2][1]),
                        vec3_len(mat.m[0][2], mat.m[1][2], mat.m[2][2])
                    );
                }
                return None;
            };
            Some(pose)
        }
    }

    fn sync_dash_slot_transform(
        &mut self,
        slot_idx: usize,
        prefetched_pose: Option<DashAnchorPose>,
        z_offset_meters: f32,
    ) -> bool {
        let Some(pose) = prefetched_pose.or_else(|| self.query_anchor_pose()) else {
            return false;
        };
        let mat = offset_pose_along_z(pose.mat, z_offset_meters);
        let width = pose.world_width;
        let slot = self.dash_slots[slot_idx];
        let moved = match self.dash_slot_mat[slot_idx] {
            None => true,
            Some(prev) => (0..3).any(|r| (0..4).any(|c| (mat[r][c] - prev[r][c]).abs() > 0.0005)),
        };
        let width_changed = (width - self.dash_slot_width[slot_idx]).abs() > 0.001;
        let mut xf_ok = !moved;
        let mut width_ok = !width_changed;
        // SAFETY: `self.overlay` and `slot` are valid while connected.
        unsafe {
            let ov = &*self.overlay;
            if moved {
                xf_ok = ov.SetOverlayTransformAbsolute.is_some_and(|set_xf| {
                    let mut m = sys::HmdMatrix34_t { m: mat };
                    set_xf(
                        slot,
                        sys::ETrackingUniverseOrigin_TrackingUniverseStanding,
                        &mut m,
                    ) == sys::EVROverlayError_VROverlayError_None
                });
                if xf_ok {
                    self.dash_slot_mat[slot_idx] = Some(mat);
                }
            }
            if width_changed {
                width_ok = ov.SetOverlayWidthInMeters.is_some_and(|set_w| {
                    set_w(slot, width) == sys::EVROverlayError_VROverlayError_None
                });
                if width_ok {
                    self.dash_slot_width[slot_idx] = width;
                    dash_trace!("sync slot={} world_w={:.3} z={:.3}", slot_idx, width, z_offset_meters);
                }
            }
        }
        xf_ok && width_ok && self.dash_slot_mat[slot_idx].is_some() && self.dash_slot_width[slot_idx] > 0.0
    }
}

/// Drain any queued OpenVR events on an auxiliary overlay handle in a bounded loop.
///
/// # Safety
/// `ov` and `handle` must be valid OpenVR objects for the duration of the call.
unsafe fn drain_overlay_events(ov: &sys::VR_IVROverlay_FnTable, handle: sys::VROverlayHandle_t) {
    if let Some(poll_fn) = ov.PollNextOverlayEvent {
        // SAFETY: caller guarantees `ov` and `handle` are valid.
        let mut event = unsafe { std::mem::zeroed::<sys::VREvent_t>() };
        let event_size = std::mem::size_of::<sys::VREvent_t>() as u32;
        for _ in 0..64 {
            if !unsafe { poll_fn(handle, &mut event, event_size) } {
                break;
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

/// Outcome of probing the OS process table for `vrserver.exe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
enum VrServerProbe {
    Running(u32),
    NotFound,
    Unknown,
}

/// Pure decision logic for whether a `vrserver.exe` probe allows attaching, returning
/// `(decision, next_stale_pid)`. Only `NotFound` clears a recorded stale PID; `Unknown`
/// (`EnumProcesses` failure/truncation) preserves it so a dying `vrserver.exe` is never
/// attached to after a transient enumeration error.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn evaluate_vrserver_probe(
    probe: VrServerProbe,
    stale_pid: u32,
) -> (Result<u32, &'static str>, u32) {
    match probe {
        VrServerProbe::NotFound => (Err("vrserver.exe is not running"), 0),
        VrServerProbe::Unknown => (
            Err("failed to query running processes for vrserver.exe"),
            stale_pid,
        ),
        VrServerProbe::Running(pid) => {
            if stale_pid != 0 && stale_pid == pid {
                (Err("previous vrserver.exe is still shutting down"), stale_pid)
            } else {
                (Ok(pid), stale_pid)
            }
        }
    }
}

/// PID of the `vrserver.exe` instance active when we last observed `VREvent_Quit` (0 = none).
#[cfg(target_os = "windows")]
static STALE_VRSERVER_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(target_os = "windows")]
fn probe_windows_process_pid(target_exe: &str) -> VrServerProbe {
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
            return VrServerProbe::Unknown;
        }
        if needed < byte_len {
            break needed as usize;
        }
        if pids.len() >= 16384 {
            return VrServerProbe::Unknown;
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
                return VrServerProbe::Running(pid);
            }
        }
    }
    VrServerProbe::NotFound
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
    use super::{
        DASHBOARD_ANCHOR_W, DASHBOARD_PIXEL_W, DASHBOARD_Z_BACK_METERS, DASHBOARD_Z_FRONT_METERS,
        DashCoordSpace, VrServerProbe, VsyncSwapPhase, classify_dash_coord_space,
        clean_windows_path_str, evaluate_vrserver_probe, extract_anchor_pose, json_escape,
        offset_pose_along_z, vec3_cross, vec3_dot, vec3_len, vsync_swap_phase,
    };

    #[test]
    fn vrserver_probe_stale_pid_lifecycle() {
        // Fresh SteamVR session with no stale PID: allowed.
        assert_eq!(
            evaluate_vrserver_probe(VrServerProbe::Running(20596), 0),
            (Ok(20596), 0)
        );
        // After VREvent_Quit marks PID 20596 stale: same PID is blocked while exiting.
        let (res, next) = evaluate_vrserver_probe(VrServerProbe::Running(20596), 20596);
        assert!(res.is_err());
        assert_eq!(next, 20596);
        // Transient EnumProcesses failure/truncation must NOT clear stale PID.
        let (res, next) = evaluate_vrserver_probe(VrServerProbe::Unknown, 20596);
        assert!(res.is_err());
        assert_eq!(next, 20596);
        // Once vrserver.exe actually exits (NotFound), stale PID clears to 0.
        let (res, next) = evaluate_vrserver_probe(VrServerProbe::NotFound, 20596);
        assert!(res.is_err());
        assert_eq!(next, 0);
        // A new vrserver.exe session with a different PID is allowed even if NotFound was missed.
        assert_eq!(
            evaluate_vrserver_probe(VrServerProbe::Running(31000), 20596),
            (Ok(31000), 20596)
        );
    }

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

    #[test]
    fn scaled_dashboard_anchor_separates_front_and_back_z_without_z_fighting() {
        let scale = 0.41_f32;
        let raw_w = 1.85_f32;
        let world_w = raw_w * scale;

        for s in [0.15_f32, 0.41, 1.0, 2.0] {
            let ww = raw_w * s;
            assert_eq!(
                classify_dash_coord_space(ww / DASHBOARD_PIXEL_W, ww),
                Some(DashCoordSpace::MouseScale)
            );
            assert_eq!(
                classify_dash_coord_space(ww / DASHBOARD_ANCHOR_W as f32, ww),
                Some(DashCoordSpace::Texture)
            );
            assert_eq!(
                classify_dash_coord_space(ww, ww),
                Some(DashCoordSpace::Normalized)
            );
        }

        let rot = crate::vr::headset_relative_matrix([0.2, 1.3, -1.4], 15.0, 30.0);
        let mut scaled_rot = rot;
        for row in &mut scaled_rot {
            for cell in &mut row[..3] {
                *cell *= scale;
            }
        }
        let pose = extract_anchor_pose(scaled_rot, raw_w, false).expect("valid rotated pose");
        assert!((pose.world_width - world_w).abs() < 1e-4);

        const {
            assert!(
                DASHBOARD_Z_BACK_METERS > 0.0,
                "retiring back slot must sit strictly in front of z=0 anchor plane"
            );
            assert!(
                DASHBOARD_Z_FRONT_METERS - DASHBOARD_Z_BACK_METERS >= 0.005 - 1e-6,
                "front/back constants must stay at least 5 mm apart"
            );
        }
        let front = offset_pose_along_z(pose.mat, DASHBOARD_Z_FRONT_METERS);
        let back = offset_pose_along_z(pose.mat, DASHBOARD_Z_BACK_METERS);
        let delta = [
            front[0][3] - back[0][3],
            front[1][3] - back[1][3],
            front[2][3] - back[2][3],
        ];
        let dz = vec3_len(delta[0], delta[1], delta[2]);
        assert!(
            (dz - (DASHBOARD_Z_FRONT_METERS - DASHBOARD_Z_BACK_METERS)).abs() < 1e-5,
            "front/back must stay strictly separated along Z to prevent Z-fighting (got {dz})"
        );
        let rx = [pose.mat[0][0], pose.mat[1][0], pose.mat[2][0]];
        let ry = [pose.mat[0][1], pose.mat[1][1], pose.mat[2][1]];
        let rz = [pose.mat[0][2], pose.mat[1][2], pose.mat[2][2]];
        assert!(
            vec3_dot(delta, rz) >= 0.005 - 1e-5,
            "front slot must sit strictly ahead of back slot along +Z"
        );
        assert!((vec3_dot(vec3_cross(rx, ry), rz) - 1.0).abs() < 1e-5);

        // Reflected / anisotropic / degenerate matrices remain rejected.
        let reflected = [
            [-scale, 0.0, 0.0, 0.0],
            [0.0, scale, 0.0, 0.0],
            [0.0, 0.0, scale, -1.5],
        ];
        assert!(extract_anchor_pose(reflected, raw_w, false).is_none());
    }

    #[test]
    fn vsync_swap_phase_selects_post_vsync_window_and_clamps_invalid_inputs() {
        let p90 = 1.0 / 90.0_f32;
        assert_eq!(vsync_swap_phase(0.001, p90), VsyncSwapPhase::Ready);
        assert_eq!(
            vsync_swap_phase(p90 * 0.44, p90),
            VsyncSwapPhase::Ready
        );
        match vsync_swap_phase(p90 * 0.70, p90) {
            VsyncSwapPhase::Wait(d) => {
                let ms = d.as_secs_f32() * 1000.0;
                assert!((2.8..=3.8).contains(&ms), "expected ~3.3ms wait, got {ms}ms");
            }
            VsyncSwapPhase::Ready => panic!("late frame phase should wait for next vsync"),
        }
        // Invalid/NaN/negative inputs fail open to Ready instead of stalling swaps.
        assert_eq!(vsync_swap_phase(f32::NAN, p90), VsyncSwapPhase::Ready);
        assert_eq!(vsync_swap_phase(-0.002, p90), VsyncSwapPhase::Ready);
        assert_eq!(vsync_swap_phase(0.001, 0.0), VsyncSwapPhase::Ready);
    }
}
