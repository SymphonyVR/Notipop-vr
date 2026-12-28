#[cfg(feature = "steamvr")]
pub mod steamvr;

use std::fmt;

use crate::config::OverlayConfig;

/// Runtime lifecycle signal reported by a VR presenter during bounded health checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VrRuntimeStatus {
    Connected,
    Disconnected,
    QuitRequested,
}

/// Platform-independent pointer and visibility events emitted by the SteamVR dashboard tab.
/// Coordinates are normalized to top-down pixels (`0..width`, `0..height`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DashboardEvent {
    Shown,
    Hidden,
    PointerMove { x: f32, y: f32 },
    PointerDown { x: f32, y: f32 },
    PointerUp { x: f32, y: f32 },
    PointerLeave,
}

/// Errors returned by VR overlay presentation backends.
#[derive(Debug, Clone)]
pub enum VrError {
    RuntimeNotInstalled,
    RuntimeNotRunning(String),
    OverlayError(String),
    InvalidPayload(&'static str),
}

impl fmt::Display for VrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RuntimeNotInstalled => write!(f, "VR runtime is not installed"),
            Self::RuntimeNotRunning(msg) => write!(f, "VR runtime unavailable: {msg}"),
            Self::OverlayError(msg) => write!(f, "VR overlay error: {msg}"),
            Self::InvalidPayload(msg) => write!(f, "invalid overlay pixel payload: {msg}"),
        }
    }
}

impl std::error::Error for VrError {}

/// Compile-time VR presentation contract (static dispatch via generics; no `dyn` in hot paths).
pub trait VrPresenter {
    fn is_connected(&self) -> bool;
    fn try_connect(&mut self, config: &OverlayConfig) -> Result<bool, VrError>;
    fn poll_runtime_events(&mut self) -> VrRuntimeStatus;
    fn configure_overlay(&mut self, config: &OverlayConfig) -> Result<(), VrError>;
    /// Optional HMD-matched offscreen resolution (`width_px`, `height_px`) derived from the
    /// connected headset's recommended eye target and projection FOV.
    fn recommended_overlay_resolution(&self, _config: &OverlayConfig) -> Option<(u32, u32)> {
        None
    }
    fn submit_rgba8(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<(), VrError>;
    fn set_alpha(&mut self, alpha: f32) -> Result<(), VrError>;
    /// Scale the live overlay width symmetrically around its center for pop-in/pop-out
    /// animations without re-rendering or re-uploading pixels.
    fn set_width_scale(&mut self, _scale: f32) -> Result<(), VrError> {
        Ok(())
    }
    fn show(&mut self) -> Result<(), VrError>;
    fn hide(&mut self) -> Result<(), VrError>;
    /// Whether the SteamVR system dashboard is currently open (any tab).
    fn is_dashboard_visible(&self) -> bool {
        false
    }
    /// Whether our specific settings tab is currently the active foreground dashboard tab.
    fn is_dashboard_tab_active(&self) -> bool {
        false
    }
    /// Drain pending dashboard tab input/visibility events into `out` (reusing allocation).
    fn poll_dashboard_events(&mut self, _out: &mut Vec<DashboardEvent>) {}
    /// Absolute instant when a deferred post-vsync dashboard swap should be polled again.
    /// Implementations return a cached `Instant` (zero IPC per loop iteration; `None` when idle).
    fn dashboard_swap_due_at(&self) -> Option<std::time::Instant> {
        None
    }
    /// Returns `true` once if the presenter switched dashboard submission paths mid-session
    /// and needs a fresh frame to avoid leaving a blank panel.
    fn take_dashboard_repaint_needed(&mut self) -> bool {
        false
    }
    /// Returns `true` once if the user explicitly clicked SteamVR's dashboard Close (`X`)
    /// button (`VREvent_OverlayClosed`), signaling Notipop-VR to exit cleanly instead of
    /// disconnecting and reconnecting.
    fn take_close_requested(&mut self) -> bool {
        false
    }
    /// Whether notification overlays submitted to this presenter should always use premultiplied
    /// RGBA8 (`VROverlayFlags_IsPremultiplied = true`) for clean compositor mipmaps and filtering,
    /// even when loading a legacy RON config saved with `premultiplied_alpha: false`.
    fn prefers_premultiplied_overlay_alpha(&self) -> bool {
        false
    }
    /// Whether dashboard frames submitted to this presenter should use premultiplied RGBA8
    /// (recommended for SteamVR compositor mipmaps and bilinear filtering).
    fn dashboard_uses_premultiplied_alpha(&self) -> bool {
        false
    }
    /// Upload a freshly rendered RGBA8 frame for the settings dashboard tab.
    fn submit_dashboard_rgba8(
        &mut self,
        _width: u32,
        _height: u32,
        _rgba: &[u8],
    ) -> Result<(), VrError> {
        Ok(())
    }
    /// Release the compositor texture backing the settings dashboard tab while inactive.
    fn clear_dashboard_texture(&mut self) {}
    /// Control whether the notification preview overlay stays visible inside the SteamVR dashboard.
    fn set_visible_in_dashboard(&mut self, _visible: bool) -> Result<(), VrError> {
        Ok(())
    }
    /// Register the standalone executable's SteamVR manifest on connect and apply `default_enable`
    /// only when not yet registered (so subsequent SteamVR-side changes are respected).
    fn ensure_autostart_registered(&mut self, _default_enable: bool) -> Result<(), VrError> {
        Ok(())
    }
    /// Explicitly enable or disable SteamVR auto-launch for this executable.
    fn set_autostart_enabled(&mut self, _enable: bool) -> Result<(), VrError> {
        Ok(())
    }
    /// Query actual SteamVR auto-launch state when installed and connected.
    fn is_autostart_enabled(&self) -> Option<bool> {
        None
    }
    fn shutdown(&mut self);
}

/// Deterministic zero-overhead presenter used for headless verification, tests, and benchmarks.
#[derive(Debug, Default)]
pub struct HeadlessPresenter {
    pub connected: bool,
    pub visible: bool,
    pub current_alpha: f32,
    pub current_width_scale: f32,
    pub submit_count: u64,
    pub alpha_update_count: u64,
    pub scale_update_count: u64,
    pub show_count: u64,
    pub hide_count: u64,
    pub configure_count: u64,
    pub last_configured_overlay: Option<OverlayConfig>,
    pub last_dimensions: (u32, u32),
    pub last_payload_bytes: usize,
    pub fail_next_submit: bool,
    pub simulate_quit: bool,
    pub simulated_hmd_resolution: Option<(u32, u32)>,
    pub dashboard_visible: bool,
    pub dashboard_tab_active: bool,
    pub dashboard_events: Vec<DashboardEvent>,
    pub dashboard_submit_count: u64,
    pub dashboard_clear_count: u64,
    pub simulate_dashboard_repaint_needed: bool,
    pub simulate_close_requested: bool,
    pub simulated_dashboard_swap_due_at: Option<std::time::Instant>,
    pub dashboard_poll_count: u64,
    pub simulate_prefers_premultiplied_overlay_alpha: bool,
    pub last_dashboard_dimensions: (u32, u32),
    pub last_dashboard_payload_bytes: usize,
    pub visible_in_dashboard: bool,
    pub autostart_registered: bool,
    pub autostart_enabled: Option<bool>,
    pub autostart_set_count: u64,
}

impl HeadlessPresenter {
    pub fn new_connected() -> Self {
        Self {
            connected: true,
            current_width_scale: 1.0,
            ..Self::default()
        }
    }
}

impl VrPresenter for HeadlessPresenter {
    fn is_connected(&self) -> bool {
        self.connected
    }

    fn try_connect(&mut self, config: &OverlayConfig) -> Result<bool, VrError> {
        self.connected = true;
        self.current_alpha = config.opacity;
        Ok(true)
    }

    fn poll_runtime_events(&mut self) -> VrRuntimeStatus {
        if self.simulate_quit {
            self.simulate_quit = false;
            self.connected = false;
            self.visible = false;
            return VrRuntimeStatus::QuitRequested;
        }
        if self.connected {
            VrRuntimeStatus::Connected
        } else {
            VrRuntimeStatus::Disconnected
        }
    }

    fn configure_overlay(&mut self, config: &OverlayConfig) -> Result<(), VrError> {
        if !self.connected {
            return Err(VrError::RuntimeNotRunning("headless disconnected".into()));
        }
        self.current_alpha = config.opacity;
        self.current_width_scale = 1.0;
        self.configure_count += 1;
        self.last_configured_overlay = Some(config.clone());
        Ok(())
    }

    fn recommended_overlay_resolution(&self, _config: &OverlayConfig) -> Option<(u32, u32)> {
        self.connected.then_some(self.simulated_hmd_resolution).flatten()
    }

    fn submit_rgba8(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<(), VrError> {
        if !self.connected {
            return Err(VrError::RuntimeNotRunning("headless disconnected".into()));
        }
        if self.fail_next_submit {
            self.fail_next_submit = false;
            return Err(VrError::OverlayError("simulated submit failure".into()));
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or(VrError::InvalidPayload("dimensions overflow"))?;
        if rgba.len() != expected {
            return Err(VrError::InvalidPayload("RGBA8 length mismatch"));
        }
        self.submit_count += 1;
        self.last_dimensions = (width, height);
        self.last_payload_bytes = rgba.len();
        Ok(())
    }

    fn set_alpha(&mut self, alpha: f32) -> Result<(), VrError> {
        if !self.connected {
            return Err(VrError::RuntimeNotRunning("headless disconnected".into()));
        }
        self.current_alpha = if alpha.is_finite() {
            alpha.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.alpha_update_count += 1;
        Ok(())
    }

    fn set_width_scale(&mut self, scale: f32) -> Result<(), VrError> {
        if !self.connected {
            return Err(VrError::RuntimeNotRunning("headless disconnected".into()));
        }
        self.current_width_scale = if scale.is_finite() {
            scale.clamp(0.1, 2.0)
        } else {
            1.0
        };
        self.scale_update_count += 1;
        Ok(())
    }

    fn show(&mut self) -> Result<(), VrError> {
        if !self.connected {
            return Err(VrError::RuntimeNotRunning("headless disconnected".into()));
        }
        self.visible = true;
        self.show_count += 1;
        Ok(())
    }

    fn hide(&mut self) -> Result<(), VrError> {
        if !self.connected {
            return Err(VrError::RuntimeNotRunning("headless disconnected".into()));
        }
        self.visible = false;
        self.hide_count += 1;
        Ok(())
    }

    fn is_dashboard_visible(&self) -> bool {
        self.connected && self.dashboard_visible
    }

    fn is_dashboard_tab_active(&self) -> bool {
        self.connected && self.dashboard_visible && self.dashboard_tab_active
    }

    fn poll_dashboard_events(&mut self, out: &mut Vec<DashboardEvent>) {
        out.clear();
        if self.connected {
            self.dashboard_poll_count += 1;
            if !self.dashboard_events.is_empty() {
                out.append(&mut self.dashboard_events);
            }
        }
    }

    fn dashboard_swap_due_at(&self) -> Option<std::time::Instant> {
        self.connected.then_some(self.simulated_dashboard_swap_due_at).flatten()
    }

    fn take_dashboard_repaint_needed(&mut self) -> bool {
        std::mem::take(&mut self.simulate_dashboard_repaint_needed)
    }

    fn take_close_requested(&mut self) -> bool {
        std::mem::take(&mut self.simulate_close_requested)
    }

    fn prefers_premultiplied_overlay_alpha(&self) -> bool {
        self.simulate_prefers_premultiplied_overlay_alpha
    }

    fn submit_dashboard_rgba8(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), VrError> {
        if !self.connected {
            return Err(VrError::RuntimeNotRunning("headless disconnected".into()));
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or(VrError::InvalidPayload("dashboard dimensions overflow"))?;
        if rgba.len() != expected {
            return Err(VrError::InvalidPayload("dashboard RGBA8 length mismatch"));
        }
        self.dashboard_submit_count += 1;
        self.last_dashboard_dimensions = (width, height);
        self.last_dashboard_payload_bytes = rgba.len();
        Ok(())
    }

    fn clear_dashboard_texture(&mut self) {
        self.dashboard_clear_count += 1;
    }

    fn set_visible_in_dashboard(&mut self, visible: bool) -> Result<(), VrError> {
        if !self.connected {
            return Err(VrError::RuntimeNotRunning("headless disconnected".into()));
        }
        self.visible_in_dashboard = visible;
        Ok(())
    }

    fn ensure_autostart_registered(&mut self, default_enable: bool) -> Result<(), VrError> {
        if !self.connected {
            return Err(VrError::RuntimeNotRunning("headless disconnected".into()));
        }
        if !self.autostart_registered {
            self.autostart_registered = true;
            self.autostart_enabled = Some(default_enable);
        }
        Ok(())
    }

    fn set_autostart_enabled(&mut self, enable: bool) -> Result<(), VrError> {
        if !self.connected {
            return Err(VrError::RuntimeNotRunning("headless disconnected".into()));
        }
        self.autostart_registered = true;
        self.autostart_enabled = Some(enable);
        self.autostart_set_count += 1;
        Ok(())
    }

    fn is_autostart_enabled(&self) -> Option<bool> {
        self.connected.then_some(self.autostart_enabled).flatten()
    }

    fn shutdown(&mut self) {
        self.connected = false;
        self.visible = false;
        self.dashboard_visible = false;
        self.dashboard_tab_active = false;
        self.visible_in_dashboard = false;
    }
}

/// Compute `(pitch_deg, yaw_deg)` so an overlay at `position_meters` faces the HMD origin
/// (`[0, 0, 0]`) squarely in OpenVR coordinates (`+X` right, `+Y` up, `-Z` forward).
pub fn look_at_eye_angles(position_meters: [f32; 3]) -> (f32, f32) {
    let [x, y, z] = position_meters;
    if !x.is_finite() || !y.is_finite() || !z.is_finite() {
        return (0.0, 0.0);
    }
    let horiz = (x * x + z * z).sqrt();
    if horiz < 0.05 {
        return (0.0, 0.0);
    }
    // `headset_relative_matrix` has front normal `[sin(yaw)*cos(pitch), -sin(pitch), cos(yaw)*cos(pitch)]`.
    // Matching `to_eye = [-x, -y, -z]` gives `yaw = atan2(-x, -z)` and `pitch = atan2(y, horiz)`.
    let yaw = (-x).atan2(-z).to_degrees().clamp(-85.0, 85.0);
    let pitch = y.atan2(horiz).to_degrees().clamp(-85.0, 85.0);
    // Canonicalize IEEE `-0.0` to `+0.0` so formatted angles never display `"-0°"`
    // or trigger spurious bit-exact dirty redraws on centered `x = 0.0` drags.
    (pitch.round() + 0.0, yaw.round() + 0.0)
}

/// Compute a 3×4 row-major OpenVR transform matrix for a headset-relative overlay.
///
/// OpenVR coordinates: `+X` right, `+Y` up, `-Z` forward.
/// Applies yaw (around `+Y`), then pitch (around `+X`), then translation `[tx, ty, tz]`.
pub fn headset_relative_matrix(
    position_meters: [f32; 3],
    pitch_deg: f32,
    yaw_deg: f32,
) -> [[f32; 4]; 3] {
    let p = pitch_deg.to_radians();
    let y = yaw_deg.to_radians();
    let (sp, cp) = p.sin_cos();
    let (sy, cy) = y.sin_cos();

    // R = R_y(yaw) * R_x(pitch)
    [
        [cy, sy * sp, sy * cp, position_meters[0]],
        [0.0, cp, -sp, position_meters[1]],
        [-sy, cy * sp, cy * cp, position_meters[2]],
    ]
}

/// Recover the 100% HMD distortion-compensated eye width for overlay PPD calculations,
/// independent of SteamVR's global game `supersampleScale` (which can be e.g. `0.20` while
/// High Quality overlays still composite at native panel resolution).
///
/// Leaves `ppd_oversample` as the sole explicit texel-to-HMD-pixel ratio (no hidden extra
/// multiplier). When `supersample_manual_override == Some(false)` (legacy SteamVR 1.x auto
/// mode where a stale `supersampleScale` key may remain on disk), `supersample_scale` is ignored.
pub fn normalize_overlay_eye_width(
    raw_eye_w: u32,
    supersample_scale: Option<f32>,
    supersample_manual_override: Option<bool>,
) -> u32 {
    if raw_eye_w == 0 {
        return 0;
    }
    let ss_linear = if supersample_manual_override == Some(false) {
        1.0
    } else {
        match supersample_scale {
            // Continuous clamp across all finite positive scales (no jump at 0.10 or 4.0).
            Some(ss) if ss.is_finite() && ss > 0.0 => ss.clamp(0.10, 4.0).sqrt(),
            _ => 1.0,
        }
    };
    let base_100pct_w = (raw_eye_w as f32) / ss_linear;
    base_100pct_w.round().clamp(512.0, 8192.0) as u32
}

/// Compute an HMD-PPD-matched overlay buffer resolution `(width, height)` aligned to
/// multiples of 4 so SteamVR compositor sampling stays crisp across viewing distance,
/// physical width, and cylindrical curvature.
///
/// `eye_width` is the overlay-normalized 100% HMD eye target width (independent of game
/// supersampling), and `tan_span_x` is `|right - left|` from `IVRSystem::GetProjectionRaw`.
pub fn compute_hmd_matched_resolution(
    eye_width: u32,
    tan_span_x: f32,
    config: &OverlayConfig,
) -> Option<(u32, u32)> {
    if eye_width == 0 || !tan_span_x.is_finite() || tan_span_x <= 0.1 {
        return None;
    }
    let [px, py, pz] = config.position_meters;
    let dist = (px * px + py * py + pz * pz).sqrt();
    if !dist.is_finite() || dist < 0.15 {
        return None;
    }
    let phys_w = if config.physical_width_meters.is_finite() {
        config.physical_width_meters.clamp(0.10, 2.0)
    } else {
        0.41
    };
    let oversample = if config.ppd_oversample.is_finite() {
        config.ppd_oversample.clamp(1.0, 2.0)
    } else {
        1.20
    };
    let curvature = if config.curvature.is_finite() {
        config.curvature.clamp(0.0, 1.0)
    } else {
        0.0
    };

    // OpenVR's `SetOverlayCurvature(c)` wraps arc width `W` onto a cylinder of radius
    // `R = W / (2*pi*c)` (half-arc `phi = pi*c`). The outer edges curve closer toward the
    // eye by sagitta `s = R * (1 - cos(min(phi, pi/2)))`, increasing perceived angular size
    // and requiring denser texels along curved edges. Beyond `c = 0.50` (`>180°` wrap),
    // the cylinder's maximum forward protrusion equals `R` itself and shrinks as `R` tightens.
    let effective_dist = if curvature > 1e-4 {
        let half_arc = std::f32::consts::PI * curvature;
        let radius = phys_w / (2.0 * half_arc);
        let sagitta = radius * (1.0 - half_arc.min(std::f32::consts::FRAC_PI_2).cos());
        (dist - sagitta).max(dist * 0.5).max(0.15)
    } else {
        dist
    };

    let hmd_px_w = (eye_width as f32) * ((phys_w / effective_dist) / tan_span_x);
    let raw_w = (hmd_px_w * oversample).round();
    if !raw_w.is_finite() {
        return None;
    }
    let target_w = round_to_mult4((raw_w as u32).clamp(512, 1280), 512, 1280);

    let aspect_h_over_w = (config.height_px.max(96) as f32) / (config.width_px.max(256) as f32);
    let raw_h = ((target_w as f32) * aspect_h_over_w).round() as u32;
    let target_h = round_to_mult4(raw_h.clamp(160, 512), 160, 512);
    Some((target_w, target_h))
}

#[inline]
fn round_to_mult4(val: u32, min: u32, max: u32) -> u32 {
    let rounded = (val.saturating_add(2)) & !3;
    rounded.clamp(min, max)
}

/// Generate a crisp 128x128 straight-alpha RGBA8 taskbar icon (suitable for PNG export).
pub fn build_dashboard_thumbnail_rgba8() -> Vec<u8> {
    build_dashboard_thumbnail_rgba8_with_alpha(false)
}

/// Generate a crisp 128x128 RGBA8 taskbar icon (dark rounded slate tile + notification card glyph)
/// with 4x4 stratified supersampled anti-aliasing on rounded corners, glass rim, and alert dot.
pub fn build_dashboard_thumbnail_rgba8_with_alpha(premultiplied: bool) -> Vec<u8> {
    const SIZE: usize = 128;
    const SUB: [f32; 4] = [0.125, 0.375, 0.625, 0.875];
    let mut out = vec![0u8; SIZE * SIZE * 4];
    let half = SIZE as f32 * 0.5;
    let r = 28.0_f32;
    let b = half - r;

    for y in 0..SIZE {
        let py_c = y as f32 + 0.5;
        let qy_c = (py_c - half).abs() - b;
        for x in 0..SIZE {
            let px_c = x as f32 + 0.5;
            let qx_c = (px_c - half).abs() - b;
            let dist_c = qx_c.max(0.0).hypot(qy_c.max(0.0)) + qx_c.max(qy_c).min(0.0) - r;
            if dist_c >= 0.85 {
                continue;
            }

            let (cov, rim) = if dist_c <= -3.7 {
                (1.0, 0.0)
            } else {
                let mut inside = 0.0_f32;
                let mut rim_sum = 0.0_f32;
                for &sy in &SUB {
                    let qy = (y as f32 + sy - half).abs() - b;
                    for &sx in &SUB {
                        let qx = (x as f32 + sx - half).abs() - b;
                        let d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
                        if d < 0.0 {
                            inside += 1.0;
                            let rt = ((d + 3.0) / 3.0).clamp(0.0, 1.0);
                            rim_sum += rt * rt * (3.0 - 2.0 * rt) * 0.65;
                        }
                    }
                }
                if inside == 0.0 {
                    continue;
                }
                (inside * (1.0 / 16.0), rim_sum / inside)
            };

            let t = py_c / SIZE as f32;
            let mut cr = 26.0 + (14.0 - 26.0) * t;
            let mut cg = 36.0 + (20.0 - 36.0) * t;
            let mut cb = 58.0 + (34.0 - 58.0) * t;

            // Smooth 4x4-averaged blue rim highlight along the outer rounded tile contour.
            if rim > 0.0 {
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
            // Supersampled alert dot on top-right corner of the card glyph.
            let dot_dist = (px_c - 96.0).hypot(py_c - 42.0);
            if dot_dist <= 10.35 {
                let dot_cov = if dot_dist <= 8.65 {
                    1.0
                } else {
                    let mut hits = 0.0_f32;
                    for &sy in &SUB {
                        for &sx in &SUB {
                            if (x as f32 + sx - 96.0).hypot(y as f32 + sy - 42.0) <= 9.5 {
                                hits += 1.0;
                            }
                        }
                    }
                    hits * (1.0 / 16.0)
                };
                cr = cr * (1.0 - dot_cov) + 96.0 * dot_cov;
                cg = cg * (1.0 - dot_cov) + 165.0 * dot_cov;
                cb = cb * (1.0 - dot_cov) + 250.0 * dot_cov;
            }

            let off = (y * SIZE + x) * 4;
            if premultiplied {
                out[off] = (cr * cov + 0.5).clamp(0.0, 255.0) as u8;
                out[off + 1] = (cg * cov + 0.5).clamp(0.0, 255.0) as u8;
                out[off + 2] = (cb * cov + 0.5).clamp(0.0, 255.0) as u8;
            } else {
                out[off] = cr.clamp(0.0, 255.0) as u8;
                out[off + 1] = cg.clamp(0.0, 255.0) as u8;
                out[off + 2] = cb.clamp(0.0, 255.0) as u8;
            }
            out[off + 3] = (cov * 255.0 + 0.5) as u8;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_angles_produce_identity_rotation_with_translation() {
        let m = headset_relative_matrix([0.0, -0.18, -1.15], 0.0, 0.0);
        assert!((m[0][0] - 1.0).abs() < 1e-6);
        assert!((m[1][1] - 1.0).abs() < 1e-6);
        assert!((m[2][2] - 1.0).abs() < 1e-6);
        assert_eq!([m[0][3], m[1][3], m[2][3]], [0.0, -0.18, -1.15]);
    }

    #[test]
    fn hmd_matched_resolution_targets_bilinear_sweet_spot_and_mult4() {
        let cfg = OverlayConfig::default();
        // Pico Neo 3 Pro typical recommended eye width (~2560 px) & ~98 deg horizontal FOV (tan_span ~2.30).
        let (w, h) = compute_hmd_matched_resolution(2560, 2.30, &cfg).expect("valid resolution");
        assert_eq!(w % 4, 0);
        assert_eq!(h % 4, 0);
        assert!((512..=1280).contains(&w));
        assert!((160..=512).contains(&h));
        // 2560 * ((0.41 / 0.8064) / 2.30) * 1.20 ≈ 680 px wide x 212 px tall (with 0.15 curvature).
        assert!((620..=700).contains(&w), "unexpected width {w}");
        assert!((192..=224).contains(&h), "unexpected height {h}");
    }

    #[test]
    fn normalize_overlay_eye_width_recovers_native_res_under_low_supersample() {
        // At 20% global game supersampling (sqrt(0.20) ~= 0.4472), raw eye width ~1145 recovers
        // exact 100% baseline (~2560) with no hidden multiplier stacked on top of `ppd_oversample`.
        let eff_low_ss = normalize_overlay_eye_width(1145, Some(0.20), None);
        let eff_100_ss = normalize_overlay_eye_width(2560, Some(1.00), Some(true));
        assert!(
            (eff_low_ss as i32 - eff_100_ss as i32).abs() <= 2,
            "20% SS ({eff_low_ss}) should match 100% SS ({eff_100_ss})"
        );
        assert_eq!(eff_100_ss, 2560);

        // High global supersampling (> 1.0, e.g. 200%) recovers 100% width instead of bloating.
        let eff_high_ss = normalize_overlay_eye_width(3620, Some(2.0), Some(true));
        assert!((eff_high_ss as i32 - 2560).abs() <= 2);

        // Explicit `supersampleManualOverride = false` ignores a stale `supersampleScale`.
        assert_eq!(
            normalize_overlay_eye_width(2560, Some(0.20), Some(false)),
            2560
        );

        // Continuous clamping below 0.10 (no discontinuity between 0.05 and 0.10).
        let at_005 = normalize_overlay_eye_width(810, Some(0.05), None);
        let at_010 = normalize_overlay_eye_width(810, Some(0.10), None);
        assert_eq!(at_005, at_010);

        // Zero, negative, NaN, and Inf inputs safely fall back to unscaled/0.
        assert_eq!(normalize_overlay_eye_width(0, Some(0.20), None), 0);
        assert_eq!(normalize_overlay_eye_width(2560, Some(0.0), None), 2560);
        assert_eq!(normalize_overlay_eye_width(2560, Some(-0.5), None), 2560);
        assert_eq!(normalize_overlay_eye_width(2560, Some(f32::NAN), None), 2560);
        assert_eq!(
            normalize_overlay_eye_width(2560, Some(f32::INFINITY), None),
            2560
        );
    }

    #[test]
    fn curvature_increases_hmd_matched_resolution_proportionally() {
        let flat = OverlayConfig {
            curvature: 0.0,
            ..OverlayConfig::default()
        };
        let curved = OverlayConfig {
            curvature: 0.35,
            ..flat.clone()
        };

        let (fw, fh) = compute_hmd_matched_resolution(2560, 2.30, &flat).unwrap();
        let (cw, ch) = compute_hmd_matched_resolution(2560, 2.30, &curved).unwrap();
        assert!(cw > fw, "curved ({cw}) should exceed flat ({fw})");
        assert!(ch >= fh);

        // Extreme curvature at close distance must stay finite and bounded.
        let extreme = OverlayConfig {
            curvature: 1.0,
            position_meters: [0.0, 0.0, -0.20],
            physical_width_meters: 2.0,
            ..flat
        };
        let (ew, eh) = compute_hmd_matched_resolution(3456, 2.30, &extreme).unwrap();
        assert!((512..=1280).contains(&ew));
        assert!((160..=512).contains(&eh));
    }

    #[test]
    fn default_and_preset_orientations_face_the_viewer() {
        let cases: &[(&str, [f32; 3], f32, f32)] = &[
            ("default", [0.0, -0.28, -0.85], -18.0, 0.0),
            ("top", [0.0, 0.02, -0.85], 1.0, 0.0),
            ("center", [0.0, -0.20, -0.85], -13.0, 0.0),
            ("bottom", [0.0, -0.38, -0.85], -24.0, 0.0),
            ("bottom-left", [-0.34, -0.34, -0.88], -20.0, 21.0),
            ("bottom-right", [0.34, -0.34, -0.88], -20.0, -21.0),
        ];
        for &(name, pos, pitch, yaw) in cases {
            let m = headset_relative_matrix(pos, pitch, yaw);
            let nx = m[0][2];
            let ny = m[1][2];
            let nz = m[2][2];
            let len = (pos[0] * pos[0] + pos[1] * pos[1] + pos[2] * pos[2]).sqrt();
            let to_eye = [-pos[0] / len, -pos[1] / len, -pos[2] / len];
            let dot = nx * to_eye[0] + ny * to_eye[1] + nz * to_eye[2];
            assert!(
                dot > 0.999,
                "preset {name} does not face the HMD (dot={dot:.5}, normal=[{nx:.3},{ny:.3},{nz:.3}], to_eye={to_eye:?})"
            );

            // Also verify `look_at_eye_angles` produces an eye-facing normal directly.
            let (ap, ay) = look_at_eye_angles(pos);
            assert_ne!(ap.to_bits(), (-0.0_f32).to_bits(), "preset {name} pitch emitted -0.0");
            assert_ne!(ay.to_bits(), (-0.0_f32).to_bits(), "preset {name} yaw emitted -0.0");
            let am = headset_relative_matrix(pos, ap, ay);
            let adot = am[0][2] * to_eye[0] + am[1][2] * to_eye[1] + am[2][2] * to_eye[2];
            assert!(adot > 0.999, "look_at_eye_angles({pos:?}) -> ({ap}, {ay}) dot={adot:.5}");
        }
        assert_eq!(look_at_eye_angles([0.0, 0.5, 0.0]), (0.0, 0.0));
        assert_eq!(look_at_eye_angles([f32::NAN, 0.0, -1.0]), (0.0, 0.0));
    }
}
