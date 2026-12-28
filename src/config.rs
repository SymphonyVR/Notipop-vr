use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Top-level RON configuration for the VR Notification System.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub overlay: OverlayConfig,
    pub behavior: BehaviorConfig,
    pub filter: FilterConfig,
    pub updates: UpdateConfig,
}

/// When a verified update downloaded from GitHub Releases should be installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum UpdateInstallTiming {
    /// Download, verify, show a popup, and restart right away during the same startup.
    #[default]
    SameStartup,
    /// Download and verify in the background, then apply automatically on the next startup.
    NextStartup,
}

/// GitHub Releases auto-update settings persisted in RON configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    /// Automatically check GitHub Releases on startup and download verified updates.
    pub enabled: bool,
    /// Whether verified updates install immediately (`SameStartup`) or on next launch (`NextStartup`).
    pub install_timing: UpdateInstallTiming,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            install_timing: UpdateInstallTiming::SameStartup,
        }
    }
}

/// Transition animation style for notification entry, exit, or queued promotion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TransitionStyle {
    /// Pure opacity fade (zero width scaling).
    #[default]
    Fade,
    /// Trailer-matched spring pop scale + opacity fade (`SetOverlayWidthInMeters` + `SetOverlayAlpha`).
    Pop,
}

/// Visual, spatial, and fade settings for the VR overlay card.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    /// Offscreen render target width in pixels (manual baseline: 1024).
    pub width_px: u32,
    /// Offscreen render target height in pixels (manual baseline: 320, 3.2:1 accessible aspect).
    pub height_px: u32,
    /// Physical overlay width in meters inside VR (default 0.43 m at `[0.0, -0.28, -0.85]`, ~0.895 m).
    pub physical_width_meters: f32,
    /// Headset-relative position in meters: `[+right, +up, -forward]`.
    pub position_meters: [f32; 3],
    /// Automatically orient pitch and yaw toward the HMD origin (`[0, 0, 0]`) while adjusting position.
    pub face_viewer: bool,
    /// Vertical tilt toward the viewer in degrees (negative tilts up toward eyes, positive tilts down).
    pub pitch_deg: f32,
    /// Horizontal yaw offset in degrees.
    pub yaw_deg: f32,
    /// OpenVR overlay curvature in `0.0..=1.0` (0.0 = flat, ~0.15 keeps edges perpendicular to gaze).
    pub curvature: f32,
    /// Base overlay opacity in `0.05..=1.0`.
    pub opacity: f32,
    /// Corner radius of the rounded notification card in pixels.
    pub corner_radius_px: f32,
    /// Emit premultiplied RGBA8 instead of straight RGBA8 for OpenVR `SetOverlayRaw`.
    pub premultiplied_alpha: bool,
    /// Automatically match the CPU render buffer resolution to `ppd_oversample` times the
    /// connected HMD's angular pixel footprint so SteamVR avoids >2x un-mipmapped minification.
    pub auto_match_hmd_ppd: bool,
    /// Target texel-to-HMD-pixel ratio when `auto_match_hmd_ppd` is enabled (`1.0..=2.0`, default `1.20`).
    pub ppd_oversample: f32,
    /// Edge-clamped CPU Contrast-Adaptive Sharpening strength (`0.0..=1.0`, `0.0` disables).
    pub sharpen_strength: f32,
    /// Accessibility typography scale multiplier (`0.8..=1.5`, default `1.0`).
    pub text_scale: f32,
    /// Entry animation when a fresh notification appears from idle (`Fade` or `Pop`).
    pub entry_animation: TransitionStyle,
    /// Exit animation when the last visible notification dismisses or expires (`Fade` or `Pop`).
    pub exit_animation: TransitionStyle,
    /// Transition style when cycling directly into the next queued notification (`Fade` or `Pop`).
    pub queued_transition: TransitionStyle,
    /// Fade/pop-in duration in milliseconds (0 disables entry animation).
    pub fade_in_ms: u32,
    /// Fade/pop-out duration in milliseconds (0 disables exit animation).
    pub fade_out_ms: u32,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            width_px: 1024,
            height_px: 320,
            physical_width_meters: 0.43,
            position_meters: [0.0, -0.28, -0.85],
            face_viewer: true,
            pitch_deg: -18.0,
            yaw_deg: 0.0,
            curvature: 0.15,
            opacity: 0.96,
            corner_radius_px: 26.0,
            premultiplied_alpha: true,
            auto_match_hmd_ppd: true,
            ppd_oversample: 1.20,
            sharpen_strength: 0.35,
            text_scale: 1.0,
            entry_animation: TransitionStyle::Fade,
            exit_animation: TransitionStyle::Pop,
            queued_transition: TransitionStyle::Fade,
            fade_in_ms: 120,
            fade_out_ms: 240,
        }
    }
}

/// Privacy masking level for displayed notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PrivacyMode {
    /// Display application name, title, and body normally.
    #[default]
    Off,
    /// Show application name and title, but mask the notification body.
    HideBody,
    /// Show only the application name; mask both title and body.
    HideTitleAndBody,
}

/// Windows notification listener backend preference persisted in RON configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ListenerBackendMode {
    /// Use WinRT `UserNotificationListener` when Windows Package Identity + Developer Mode /
    /// notification access are available; automatically fall back to portable `wpndatabase.db`.
    #[default]
    Auto,
    /// Prefer official WinRT `UserNotificationListener` (falls back to `WpnDb` if revoked).
    WinRt,
    /// Use the zero-Developer-Mode portable `wpndatabase.db` watcher directly.
    WpnDb,
}

/// Queue bounds, burst protection, timing, and lifecycle policies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BehaviorConfig {
    /// How long each notification stays visible in milliseconds (default 5000 ms).
    pub display_duration_ms: u64,
    /// Simultaneously visible notifications (initial release default: 1).
    pub max_visible: usize,
    /// Maximum queued pending notifications (default 16).
    pub max_pending: usize,
    /// Maximum cached application icons in memory (default 64).
    pub max_cached_icons: usize,
    /// Maximum UTF-8 byte length kept for a notification body (default 4096 bytes).
    pub max_body_bytes: usize,
    /// Maximum UTF-8 byte length kept for a notification title (default 256 bytes).
    pub max_title_bytes: usize,
    /// Deduplication window in milliseconds (default 3000 ms).
    pub dedup_window_ms: u64,
    /// Per-application burst protection sliding window in milliseconds (default 10000 ms).
    pub burst_window_ms: u64,
    /// Maximum notifications accepted per application inside `burst_window_ms` (default 5).
    pub burst_max_per_app: u32,
    /// Do-not-disturb toggle: silently drops incoming notifications while true.
    pub do_not_disturb: bool,
    /// Privacy masking mode.
    pub privacy_mode: PrivacyMode,
    /// Optional SteamVR application auto-launch registration (default: enabled on first setup;
    /// can be toggled in the SteamVR Dashboard tab or SteamVR's Startup Overlay Apps menu).
    pub autostart_with_steamvr: bool,
    /// Preferred Windows notification listener backend (`Auto`, `WinRt`, or `WpnDb`).
    pub listener_backend: ListenerBackendMode,
    /// Bounded interval for checking SteamVR runtime connectivity while idle (ms).
    pub steamvr_health_check_ms: u64,
}

impl Default for BehaviorConfig {
    fn default() -> Self {
        Self {
            display_duration_ms: 5_000,
            max_visible: 1,
            max_pending: 16,
            max_cached_icons: 64,
            max_body_bytes: 4_096,
            max_title_bytes: 256,
            dedup_window_ms: 3_000,
            burst_window_ms: 10_000,
            burst_max_per_app: 5,
            do_not_disturb: false,
            privacy_mode: PrivacyMode::Off,
            autostart_with_steamvr: true,
            listener_backend: ListenerBackendMode::Auto,
            steamvr_health_check_ms: 2_000,
        }
    }
}

/// Application filtering strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FilterMode {
    /// Allow all applications except those listed in `blocklist`.
    #[default]
    Blocklist,
    /// Allow only applications listed in `allowlist` (and not in `blocklist`).
    Allowlist,
}

/// Per-application allowlist/blocklist settings.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterConfig {
    pub mode: FilterMode,
    pub allowlist: Vec<String>,
    pub blocklist: Vec<String>,
}

/// Configuration loading/saving errors.
#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    Parse(ron::error::SpannedError),
    Serialize(ron::Error),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "configuration I/O error: {err}"),
            Self::Parse(err) => write!(f, "RON parse error: {err}"),
            Self::Serialize(err) => write!(f, "RON serialize error: {err}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl AppConfig {
    /// Clamp all user-supplied numeric values into safe, bounded ranges.
    pub fn validated(mut self) -> Self {
        let ov = &mut self.overlay;
        ov.width_px = ov.width_px.clamp(256, 2048);
        ov.height_px = ov.height_px.clamp(96, 1024);
        ov.physical_width_meters = if ov.physical_width_meters.is_finite() {
            ov.physical_width_meters.clamp(0.10, 2.0)
        } else {
            0.41
        };
        for (coord, default) in ov.position_meters.iter_mut().zip([0.0, -0.08, -0.85]) {
            if !coord.is_finite() {
                *coord = default;
            } else {
                *coord = coord.clamp(-5.0, 5.0);
            }
        }
        ov.pitch_deg = if ov.pitch_deg.is_finite() {
            ov.pitch_deg.clamp(-85.0, 85.0)
        } else {
            -5.0
        };
        ov.yaw_deg = if ov.yaw_deg.is_finite() {
            ov.yaw_deg.clamp(-180.0, 180.0)
        } else {
            0.0
        };
        ov.curvature = if ov.curvature.is_finite() {
            ov.curvature.clamp(0.0, 1.0)
        } else {
            0.15
        };
        ov.opacity = if ov.opacity.is_finite() {
            ov.opacity.clamp(0.05, 1.0)
        } else {
            0.96
        };
        let max_radius = (ov.width_px.min(ov.height_px) as f32) * 0.5;
        ov.corner_radius_px = if ov.corner_radius_px.is_finite() {
            ov.corner_radius_px.clamp(0.0, max_radius)
        } else {
            26.0_f32.min(max_radius)
        };
        ov.ppd_oversample = if ov.ppd_oversample.is_finite() {
            ov.ppd_oversample.clamp(1.0, 2.0)
        } else {
            1.20
        };
        ov.sharpen_strength = if ov.sharpen_strength.is_finite() {
            ov.sharpen_strength.clamp(0.0, 1.0)
        } else {
            0.35
        };
        ov.text_scale = if ov.text_scale.is_finite() {
            ov.text_scale.clamp(0.8, 1.5)
        } else {
            1.0
        };
        ov.fade_in_ms = ov.fade_in_ms.min(2_000);
        ov.fade_out_ms = ov.fade_out_ms.min(2_000);

        let beh = &mut self.behavior;
        beh.display_duration_ms = beh.display_duration_ms.clamp(500, 60_000);
        // Ensure fade_in + fade_out never exceed display_duration so fades never clip abruptly.
        let fade_sum = u64::from(ov.fade_in_ms) + u64::from(ov.fade_out_ms);
        if fade_sum > beh.display_duration_ms && fade_sum > 0 {
            let scale = beh.display_duration_ms as f64 / fade_sum as f64;
            ov.fade_in_ms = ((f64::from(ov.fade_in_ms) * scale).floor() as u32)
                .min(beh.display_duration_ms as u32);
            ov.fade_out_ms = ((f64::from(ov.fade_out_ms) * scale).floor() as u32)
                .min((beh.display_duration_ms as u32).saturating_sub(ov.fade_in_ms));
        }
        beh.max_visible = beh.max_visible.clamp(1, 4);
        beh.max_pending = beh.max_pending.clamp(1, 128);
        beh.max_cached_icons = beh.max_cached_icons.clamp(1, 256);
        beh.max_body_bytes = beh.max_body_bytes.clamp(128, 65_536);
        beh.max_title_bytes = beh.max_title_bytes.clamp(32, 2_048);
        beh.dedup_window_ms = beh.dedup_window_ms.min(60_000);
        beh.burst_window_ms = beh.burst_window_ms.clamp(1_000, 300_000);
        beh.burst_max_per_app = beh.burst_max_per_app.clamp(1, 100);
        beh.steamvr_health_check_ms = beh.steamvr_health_check_ms.clamp(500, 30_000);
        self
    }

    pub fn display_duration(&self) -> Duration {
        Duration::from_millis(self.behavior.display_duration_ms)
    }

    pub fn dedup_window(&self) -> Duration {
        Duration::from_millis(self.behavior.dedup_window_ms)
    }

    pub fn burst_window(&self) -> Duration {
        Duration::from_millis(self.behavior.burst_window_ms)
    }

    pub fn steamvr_health_check_interval(&self) -> Duration {
        Duration::from_millis(self.behavior.steamvr_health_check_ms)
    }

    /// Parse a RON string into a validated `AppConfig`.
    pub fn from_ron_str(source: &str) -> Result<Self, ConfigError> {
        const MAX_FILTER_ENTRIES: usize = 256;
        let cfg: Self = ron::from_str(source).map_err(ConfigError::Parse)?;
        if cfg.filter.allowlist.len() > MAX_FILTER_ENTRIES
            || cfg.filter.blocklist.len() > MAX_FILTER_ENTRIES
        {
            return Err(ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "filter allowlist/blocklist exceeds 256 entries",
            )));
        }
        Ok(cfg.validated())
    }

    /// Serialize this configuration to pretty-printed RON.
    pub fn to_ron_string(&self) -> Result<String, ConfigError> {
        ron::ser::to_string_pretty(self, ron::ser::PrettyConfig::default())
            .map_err(ConfigError::Serialize)
    }

    /// Load configuration from `path`, or return validated defaults if the file does not exist.
    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        use std::io::Read as _;
        const MAX_CONFIG_BYTES: u64 = 256 * 1024;
        let file = match fs::File::open(path) {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default().validated());
            }
            Err(err) => return Err(ConfigError::Io(err)),
        };
        let mut contents = String::new();
        file.take(MAX_CONFIG_BYTES + 1)
            .read_to_string(&mut contents)
            .map_err(ConfigError::Io)?;
        if (contents.len() as u64) > MAX_CONFIG_BYTES {
            return Err(ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "config file exceeds 256 KiB limit",
            )));
        }
        Self::from_ron_str(&contents)
    }

    /// Atomically write configuration to `path`, creating parent directories as needed.
    ///
    /// Writes to a sibling temporary file, flushes via `sync_all`, and renames over `path`
    /// so a crash or power loss mid-save can never truncate or corrupt the RON file.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        use std::io::Write as _;

        let file_name = path.file_name().ok_or_else(|| {
            ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "config path has no file name",
            ))
        })?;
        if path.is_dir() {
            return Err(ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::IsADirectory,
                "config path is a directory",
            )));
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(ConfigError::Io)?;
        }
        let body = self.to_ron_string()?;

        static ATOMIC_SAVE_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = ATOMIC_SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut tmp_name = file_name.to_os_string();
        tmp_name.push(format!(".{}.{seq}.tmp", std::process::id()));
        let tmp_path = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
            _ => std::path::PathBuf::from(tmp_name),
        };

        let write_result = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            file.write_all(body.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, path)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(ConfigError::Io(err));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ron_round_trip_preserves_defaults() {
        let cfg = AppConfig::default().validated();
        let encoded = cfg.to_ron_string().expect("serialize RON");
        let decoded = AppConfig::from_ron_str(&encoded).expect("deserialize RON");
        assert_eq!(cfg, decoded);
    }

    #[test]
    fn validation_clamps_extreme_and_non_finite_values() {
        let mut cfg = AppConfig::default();
        cfg.overlay.width_px = 10_000;
        cfg.overlay.height_px = 1;
        cfg.overlay.opacity = f32::NAN;
        cfg.overlay.curvature = f32::INFINITY;
        cfg.overlay.ppd_oversample = 99.0;
        cfg.overlay.sharpen_strength = f32::NAN;
        cfg.overlay.text_scale = 0.1;
        cfg.overlay.position_meters = [f32::INFINITY, -999.0, 0.5];
        cfg.behavior.max_pending = 9999;
        cfg.behavior.max_cached_icons = 0;

        let valid = cfg.validated();
        assert_eq!(valid.overlay.width_px, 2048);
        assert_eq!(valid.overlay.height_px, 96);
        assert_eq!(valid.overlay.opacity, 0.96);
        assert_eq!(valid.overlay.curvature, 0.15);
        assert_eq!(valid.overlay.ppd_oversample, 2.0);
        assert_eq!(valid.overlay.sharpen_strength, 0.35);
        assert_eq!(valid.overlay.text_scale, 0.8);
        assert_eq!(valid.overlay.position_meters, [0.0, -5.0, 0.5]);
        assert_eq!(valid.behavior.max_pending, 128);
        assert_eq!(valid.behavior.max_cached_icons, 1);
    }

    #[test]
    fn atomic_save_round_trips_and_leaves_no_tmp_file() {
        let dir = std::env::temp_dir().join(format!(
            "vr-notif-cfg-test-{}",
            std::process::id()
        ));
        let path = dir.join("vr-notifications.ron");
        let mut cfg = AppConfig::default().validated();
        cfg.overlay.position_meters = [0.22, -0.18, -1.45];
        cfg.overlay.physical_width_meters = 0.72;
        cfg.overlay.text_scale = 1.25;

        cfg.save(&path).expect("atomic save");
        let leftover_tmps = fs::read_dir(&dir)
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftover_tmps, 0, "atomic save must not leave .tmp behind");

        let reloaded = AppConfig::load_or_default(&path).expect("reload");
        assert_eq!(reloaded, cfg);

        // Overwriting an existing RON file must also succeed atomically without leaving `.tmp`.
        cfg.overlay.pitch_deg = -12.0;
        cfg.save(&path).expect("atomic overwrite");
        let leftover_after = fs::read_dir(&dir)
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftover_after, 0, "atomic overwrite must not leave .tmp behind");
        let overwritten = AppConfig::load_or_default(&path).expect("reload overwritten");
        assert_eq!(overwritten.overlay.pitch_deg, -12.0);

        // Missing file_name / directory path must fail cleanly without touching siblings.
        assert!(cfg.save(&dir).is_err());
        assert!(cfg.save(Path::new(".")).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_ron_without_listener_backend_defaults_to_auto() {
        let legacy_ron = r#"(
            overlay: (),
            behavior: (
                display_duration_ms: 4000,
                do_not_disturb: false,
            ),
            filter: (),
        )"#;
        let parsed: AppConfig = ron::from_str(legacy_ron).expect("parse legacy RON");
        assert_eq!(parsed.behavior.listener_backend, ListenerBackendMode::Auto);
        assert_eq!(parsed.behavior.display_duration_ms, 4000);
        assert!(parsed.updates.enabled);
        assert_eq!(parsed.updates.install_timing, UpdateInstallTiming::SameStartup);
    }
}
