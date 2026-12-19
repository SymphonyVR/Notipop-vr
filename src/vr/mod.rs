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
    pub submit_count: u64,
    pub alpha_update_count: u64,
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
        if self.connected && !self.dashboard_events.is_empty() {
            out.append(&mut self.dashboard_events);
        }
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

/// Compute an HMD-PPD-matched overlay buffer resolution `(width, height)` aligned to
/// multiples of 4 so un-mipmapped OpenVR bilinear sampling stays in the `~1.15x..1.25x`
/// sharpness sweet spot instead of suffering >2x minification aliasing.
///
/// `eye_width` comes from `IVRSystem::GetRecommendedRenderTargetSize`, and `tan_span_x`
/// is `|right - left|` from `IVRSystem::GetProjectionRaw`.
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

    let hmd_px_w = (eye_width as f32) * ((phys_w / dist) / tan_span_x);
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
        // 2560 * ((0.41 / 0.854) / 2.30) * 1.20 ≈ 640 px wide x 200 px tall.
        assert!((620..=680).contains(&w), "unexpected width {w}");
        assert!((192..=216).contains(&h), "unexpected height {h}");
    }

    #[test]
    fn default_and_preset_orientations_face_the_viewer() {
        let cases: &[(&str, [f32; 3], f32, f32)] = &[
            ("default", [0.0, -0.08, -0.85], -5.0, 0.0),
            ("top", [0.0, 0.18, -0.85], 12.0, 0.0),
            ("center", [0.0, 0.0, -0.85], 0.0, 0.0),
            ("bottom", [0.0, -0.14, -0.85], -9.0, 0.0),
            ("bottom-left", [-0.26, -0.14, -0.90], -9.0, 16.0),
            ("bottom-right", [0.26, -0.14, -0.90], -9.0, -16.0),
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
