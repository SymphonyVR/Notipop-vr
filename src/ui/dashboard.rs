//! Standable-style SteamVR Dashboard settings UI rendered on the CPU via NexaEngine Embedded
//! (`nexa-render-core` + `nexa-render-cpu`).
//!
//! Architecture & memory guarantees:
//! - [`DashboardState`] is always resident (holds the `staged` draft) so unapplied edits
//!   survive switching tabs without writing to disk.
//! - [`DashboardRenderer`] owns the `1024×720` pixel buffers + `RenderWorld` + `PreparedText`
//!   (~`8.7 MiB` active including `nexa-render-cpu`'s `LinearBand`) and is constructed **lazily**
//!   only when the SteamVR dashboard tab is actively focused, then dropped immediately (`None`)
//!   when leaving the tab or closing the dashboard (releasing renderer buffers; only the tiny
//!   `DashboardState` + `64 KiB` SteamVR taskbar thumbnail remain while connected).
//! - Strictly reactive: `render()` is called ONLY when `DashboardAction::should_render_dashboard`
//!   is `true`. Staring at the open panel without moving the laser performs 0 renders / 0 uploads.
//! - Static AOT control tables (`enum ControlId`, zero `dyn`, zero `TypeId`/`Any`).

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use nexa_render_core::{
    Bounds, DamageRect, OutputSelector, PaintKey, PanelInstance, PanelStyle, RenderNodeId,
    RenderOutputId, RenderWorld, SpatialRecord, TextAlign, TextInstance, TextRunHandle, TextStyle,
    ViewData, VisualState,
};
use nexa_render_cpu::{PreparedText, TexturePixelMirror, render_frame_with_background};

use crate::config::{
    AppConfig, ListenerBackendMode, PrivacyMode, TransitionStyle, UpdateInstallTiming,
};
use crate::platform::BackendStatus;
use crate::ui::layout::PixelRect;
use crate::updater::{GITHUB_REPO, UpdateStatus};
use crate::vr::DashboardEvent;

pub const DASHBOARD_WIDTH: u32 = 1024;
pub const DASHBOARD_HEIGHT: u32 = 720;

const CARD_PAD: u32 = 6;
const CARD_CORNER_RADIUS: f32 = 24.0;

// Visual palette matching the WCAG AAA dark translucent notification card.
const BG_TOP: [f32; 4] = [0.008, 0.012, 0.022, 1.0];
const BG_BOTTOM: [f32; 4] = [0.005, 0.008, 0.014, 1.0];
const CARD_RIM_TOP: [u8; 3] = [110, 138, 184];
const CARD_RIM_BOTTOM: [u8; 3] = [44, 58, 82];
/// Exact smoothstep rim blend weights matching `swizzle_dashboard_sdf_span`'s 4x4 SSAA edge average
/// along the 2.1 px smooth bevel on straight borders (`[-1.0, 0.0]` and `[-2.0, -1.0]`).
const DASHBOARD_STRAIGHT_RIM_WEIGHT: f32 = 0.456_18;
const DASHBOARD_STRAIGHT_RIM_INNER_WEIGHT: f32 = 0.121_55;

#[inline(always)]
fn dashboard_sdf_rim_weight(outside: f32) -> f32 {
    let t = ((outside + 2.1) / 2.1).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t) * 0.55
}

const SURFACE_PANEL: [f32; 4] = [0.018, 0.026, 0.044, 1.0];
const SURFACE_HOVER: [f32; 4] = [0.032, 0.048, 0.080, 1.0];
const SURFACE_DISABLED: [f32; 4] = [0.013, 0.014, 0.017, 1.0];
const TRACK_BG: [f32; 4] = [0.030, 0.042, 0.068, 1.0];
const ACCENT_TOP: [f32; 4] = [0.12, 0.36, 0.92, 1.0];
const ACCENT_BOTTOM: [f32; 4] = [0.08, 0.24, 0.72, 1.0];
const ACCENT_HOVER_TOP: [f32; 4] = [0.18, 0.46, 1.0, 1.0];
const ACCENT_HOVER_BOTTOM: [f32; 4] = [0.11, 0.32, 0.84, 1.0];
const SAVE_TOP: [f32; 4] = [0.04, 0.46, 0.24, 1.0];
const SAVE_BOTTOM: [f32; 4] = [0.02, 0.32, 0.16, 1.0];
const SAVE_HOVER_TOP: [f32; 4] = [0.06, 0.58, 0.32, 1.0];
const SAVE_HOVER_BOTTOM: [f32; 4] = [0.03, 0.42, 0.22, 1.0];
const BORDER_SUBTLE: [f32; 4] = [0.14, 0.20, 0.32, 0.70];
const BORDER_ACTIVE: [f32; 4] = [0.38, 0.62, 1.0, 0.90];
const BORDER_DISABLED: [f32; 4] = [0.055, 0.060, 0.068, 0.65];
const THUMB_COLOR: [f32; 4] = [0.92, 0.96, 1.0, 1.0];
const DIVIDER_COLOR: [f32; 4] = [0.055, 0.078, 0.12, 1.0];

const STATUS_SAVED_DOT: [f32; 4] = [0.08, 0.72, 0.32, 1.0];
const STATUS_APPLIED_DOT: [f32; 4] = [0.12, 0.54, 0.98, 1.0];
const STATUS_UNAPPLIED_DOT: [f32; 4] = [0.95, 0.52, 0.04, 1.0];
const STATUS_ERROR_DOT: [f32; 4] = [0.92, 0.10, 0.10, 1.0];

const TEXT_PRIMARY: [u8; 4] = [248, 251, 255, 255];
const TEXT_MUTED: [u8; 4] = [166, 184, 210, 255];
const TEXT_DISABLED: [u8; 4] = [108, 114, 126, 255];
const TEXT_ACCENT: [u8; 4] = [138, 192, 255, 255];
const TEXT_SAVED: [u8; 4] = [110, 236, 162, 255];
const TEXT_APPLIED: [u8; 4] = [130, 206, 255, 255];
const TEXT_UNAPPLIED: [u8; 4] = [255, 196, 102, 255];
const TEXT_ERROR: [u8; 4] = [255, 128, 128, 255];

/// Active tab inside the SteamVR Dashboard settings panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DashboardTab {
    #[default]
    Placement,
    Appearance,
    Animation,
    Updates,
}

/// Unambiguous 4-state Apply / Save indicator displayed in the footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistenceStatus {
    /// `staged == active && active == saved`
    Saved,
    /// `staged == active && active != saved` (active this session; not yet written to disk)
    AppliedNotSaved,
    /// `staged != active` (edits affect live preview only until Apply or Save is clicked)
    UnappliedAndUnsaved,
    /// Last explicit Save attempt failed to write `vr-notifications.ron`.
    SaveFailed,
}

impl PersistenceStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Saved => "Saved to disk",
            Self::AppliedNotSaved => "Applied — NOT saved to disk",
            Self::UnappliedAndUnsaved => "Unapplied & unsaved (preview only)",
            Self::SaveFailed => "Save failed — NOT saved to disk",
        }
    }

    const fn dot_color(self) -> [f32; 4] {
        match self {
            Self::Saved => STATUS_SAVED_DOT,
            Self::AppliedNotSaved => STATUS_APPLIED_DOT,
            Self::UnappliedAndUnsaved => STATUS_UNAPPLIED_DOT,
            Self::SaveFailed => STATUS_ERROR_DOT,
        }
    }

    const fn text_color(self) -> [u8; 4] {
        match self {
            Self::Saved => TEXT_SAVED,
            Self::AppliedNotSaved => TEXT_APPLIED,
            Self::UnappliedAndUnsaved => TEXT_UNAPPLIED,
            Self::SaveFailed => TEXT_ERROR,
        }
    }
}

/// Static identifiers for every interactive control in the dashboard panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlId {
    // Tabs (always visible)
    TabPlacement,
    TabAppearance,
    TabAnimation,
    TabUpdates,
    // Placement sliders (6)
    SliderPosX,
    SliderPosY,
    SliderDistance,
    SliderPitch,
    SliderYaw,
    SliderGuiWidth,
    // Placement quick anchor presets (5)
    PresetTop,
    PresetCenter,
    PresetBottom,
    PresetBottomLeft,
    PresetBottomRight,
    // Appearance sliders (4)
    SliderTextScale,
    SliderOpacity,
    SliderCurvature,
    SliderSharpness,
    // Animation sliders (3)
    SliderFadeIn,
    SliderFadeOut,
    SliderDuration,
    // Appearance toggles (5)
    ToggleAutoPpd,
    ToggleDnd,
    TogglePrivacy,
    ToggleAutostart,
    ToggleFaceViewer,
    // Appearance listener backend mode selector (3, synced live with OS fallback state)
    BackendAuto,
    BackendWinRt,
    BackendWpnDb,
    // Animation style selectors (6) & full-animation preview trigger (1)
    AnimEntryFade,
    AnimEntryPop,
    AnimExitFade,
    AnimExitPop,
    AnimQueuedFade,
    AnimQueuedPop,
    AnimPreviewPlay,
    // Updates tab controls (6)
    UpdateAutoOn,
    UpdateAutoOff,
    UpdateSameStartup,
    UpdateNextStartup,
    UpdateCheckNow,
    UpdateInstallNow,
    // Persistent footer buttons (5)
    FooterPreview,
    FooterRevert,
    FooterDefaults,
    FooterApply,
    FooterSave,
}

#[derive(Debug, Clone, Copy)]
struct SliderSpec {
    id: ControlId,
    label: &'static str,
    min: f32,
    max: f32,
    step: f32,
    hit_rect: PixelRect,
    track_rect: PixelRect,
    label_rect: PixelRect,
    value_rect: PixelRect,
}

#[derive(Debug, Clone, Copy)]
struct ButtonSpec {
    id: ControlId,
    label: &'static str,
    rect: PixelRect,
}

const MAX_SLIDER_ROWS: usize = 6;
const MAX_SUB_BUTTONS: usize = 5;

// Header tabs (y = 92..138, 4 tabs spanning x = 40..980 cleanly).
const TAB_PLACEMENT_BTN: ButtonSpec = ButtonSpec {
    id: ControlId::TabPlacement,
    label: "Placement & Size",
    rect: PixelRect { x: 40, y: 92, w: 256, h: 46 },
};
const TAB_APPEARANCE_BTN: ButtonSpec = ButtonSpec {
    id: ControlId::TabAppearance,
    label: "Appearance & Behavior",
    rect: PixelRect { x: 308, y: 92, w: 296, h: 46 },
};
const TAB_ANIMATION_BTN: ButtonSpec = ButtonSpec {
    id: ControlId::TabAnimation,
    label: "Animation",
    rect: PixelRect { x: 616, y: 92, w: 180, h: 46 },
};
const TAB_UPDATES_BTN: ButtonSpec = ButtonSpec {
    id: ControlId::TabUpdates,
    label: "Updates",
    rect: PixelRect { x: 808, y: 92, w: 172, h: 46 },
};

// Updates tab layout (y = 168..590).
const UPDATE_CARD_RECT: PixelRect = PixelRect { x: 44, y: 168, w: 936, h: 108 };
const UPDATE_VERSION_RECT: PixelRect = PixelRect { x: 68, y: 182, w: 480, h: 36 };
const UPDATE_REPO_RECT: PixelRect = PixelRect { x: 548, y: 186, w: 408, h: 30 };
const UPDATE_DOT_RECT: PixelRect = PixelRect { x: 68, y: 232, w: 12, h: 12 };
const UPDATE_STATUS_RECT: PixelRect = PixelRect { x: 90, y: 222, w: 866, h: 34 };
const UPDATE_AUTO_LABEL_RECT: PixelRect = PixelRect { x: 44, y: 312, w: 256, h: 36 };
const UPDATE_TIMING_LABEL_RECT: PixelRect = PixelRect { x: 44, y: 384, w: 256, h: 36 };
const UPDATE_TIMING_HINT_RECT: PixelRect = PixelRect { x: 760, y: 386, w: 220, h: 32 };
const UPDATE_FOOTNOTE_RECT: PixelRect = PixelRect { x: 44, y: 536, w: 936, h: 34 };

const UPDATE_BUTTONS: [ButtonSpec; 6] = [
    ButtonSpec {
        id: ControlId::UpdateAutoOn,
        label: "Enabled",
        rect: PixelRect { x: 312, y: 304, w: 210, h: 48 },
    },
    ButtonSpec {
        id: ControlId::UpdateAutoOff,
        label: "Disabled",
        rect: PixelRect { x: 534, y: 304, w: 210, h: 48 },
    },
    ButtonSpec {
        id: ControlId::UpdateSameStartup,
        label: "Same Startup",
        rect: PixelRect { x: 312, y: 376, w: 210, h: 48 },
    },
    ButtonSpec {
        id: ControlId::UpdateNextStartup,
        label: "Next Startup",
        rect: PixelRect { x: 534, y: 376, w: 210, h: 48 },
    },
    ButtonSpec {
        id: ControlId::UpdateCheckNow,
        label: "Check Now",
        rect: PixelRect { x: 44, y: 458, w: 260, h: 48 },
    },
    ButtonSpec {
        id: ControlId::UpdateInstallNow,
        label: "Install & Restart",
        rect: PixelRect { x: 316, y: 458, w: 280, h: 48 },
    },
];

const fn slider_row(
    row: u32,
    id: ControlId,
    label: &'static str,
    min: f32,
    max: f32,
    step: f32,
) -> SliderSpec {
    let y = 164 + row * 64;
    SliderSpec {
        id,
        label,
        min,
        max,
        step,
        hit_rect: PixelRect { x: 300, y: y + 4, w: 540, h: 44 },
        track_rect: PixelRect { x: 312, y: y + 20, w: 516, h: 12 },
        label_rect: PixelRect { x: 44, y: y + 8, w: 248, h: 36 },
        value_rect: PixelRect { x: 850, y: y + 8, w: 130, h: 36 },
    }
}

const PLACEMENT_SLIDERS: [SliderSpec; 6] = [
    slider_row(0, ControlId::SliderPosX, "Horizontal (X)", -1.20, 1.20, 0.02),
    slider_row(1, ControlId::SliderPosY, "Vertical (Y)", -0.70, 0.70, 0.02),
    slider_row(2, ControlId::SliderDistance, "Distance", 0.50, 3.00, 0.05),
    slider_row(3, ControlId::SliderPitch, "Pitch Tilt", -35.0, 35.0, 1.0),
    slider_row(4, ControlId::SliderYaw, "Yaw Angle", -45.0, 45.0, 1.0),
    slider_row(5, ControlId::SliderGuiWidth, "GUI Width", 0.25, 1.20, 0.01),
];

const PLACEMENT_PRESETS: [ButtonSpec; 5] = [
    ButtonSpec {
        id: ControlId::PresetTop,
        label: "Top",
        rect: PixelRect { x: 44, y: 556, w: 176, h: 46 },
    },
    ButtonSpec {
        id: ControlId::PresetCenter,
        label: "Center",
        rect: PixelRect { x: 232, y: 556, w: 176, h: 46 },
    },
    ButtonSpec {
        id: ControlId::PresetBottom,
        label: "Bottom",
        rect: PixelRect { x: 420, y: 556, w: 176, h: 46 },
    },
    ButtonSpec {
        id: ControlId::PresetBottomLeft,
        label: "Bottom-Left",
        rect: PixelRect { x: 608, y: 556, w: 180, h: 46 },
    },
    ButtonSpec {
        id: ControlId::PresetBottomRight,
        label: "Bottom-Right",
        rect: PixelRect { x: 800, y: 556, w: 180, h: 46 },
    },
];

const APPEARANCE_SLIDERS: [SliderSpec; 4] = [
    slider_row(0, ControlId::SliderTextScale, "Text Scale", 0.80, 1.50, 0.05),
    slider_row(1, ControlId::SliderOpacity, "Opacity", 0.30, 1.00, 0.02),
    slider_row(2, ControlId::SliderCurvature, "Curvature", 0.00, 0.60, 0.01),
    slider_row(3, ControlId::SliderSharpness, "Sharpness (CAS)", 0.00, 1.00, 0.05),
];

const ANIMATION_SLIDERS: [SliderSpec; 3] = [
    slider_row(0, ControlId::SliderFadeIn, "In Duration", 0.0, 1000.0, 10.0),
    slider_row(1, ControlId::SliderFadeOut, "Out Duration", 0.0, 1000.0, 10.0),
    slider_row(2, ControlId::SliderDuration, "Display Duration", 2.0, 15.0, 0.5),
];

const ANIM_STYLE_LABELS: [(&str, PixelRect); 3] = [
    ("Entry Style", PixelRect { x: 44, y: 376, w: 248, h: 36 }),
    ("Exit Style", PixelRect { x: 44, y: 436, w: 248, h: 36 }),
    ("Queued Style", PixelRect { x: 44, y: 496, w: 248, h: 36 }),
];

const ANIM_STYLE_BUTTONS: [ButtonSpec; 6] = [
    ButtonSpec {
        id: ControlId::AnimEntryFade,
        label: "Fade",
        rect: PixelRect { x: 312, y: 368, w: 164, h: 46 },
    },
    ButtonSpec {
        id: ControlId::AnimEntryPop,
        label: "Pop",
        rect: PixelRect { x: 488, y: 368, w: 164, h: 46 },
    },
    ButtonSpec {
        id: ControlId::AnimExitFade,
        label: "Fade",
        rect: PixelRect { x: 312, y: 428, w: 164, h: 46 },
    },
    ButtonSpec {
        id: ControlId::AnimExitPop,
        label: "Pop",
        rect: PixelRect { x: 488, y: 428, w: 164, h: 46 },
    },
    ButtonSpec {
        id: ControlId::AnimQueuedFade,
        label: "Fade",
        rect: PixelRect { x: 312, y: 488, w: 164, h: 46 },
    },
    ButtonSpec {
        id: ControlId::AnimQueuedPop,
        label: "Pop",
        rect: PixelRect { x: 488, y: 488, w: 164, h: 46 },
    },
];

const ANIM_PREVIEW_BTN: ButtonSpec = ButtonSpec {
    id: ControlId::AnimPreviewPlay,
    label: "Play Full Preview",
    rect: PixelRect { x: 312, y: 554, w: 340, h: 48 },
};
const ANIM_PREVIEW_HINT_RECT: PixelRect = PixelRect { x: 676, y: 562, w: 304, h: 36 };

const APPEARANCE_TOGGLES: [ButtonSpec; 5] = [
    ButtonSpec {
        id: ControlId::ToggleAutoPpd,
        label: "Auto PPD: ON",
        rect: PixelRect { x: 44, y: 486, w: 176, h: 48 },
    },
    ButtonSpec {
        id: ControlId::ToggleDnd,
        label: "DND: OFF",
        rect: PixelRect { x: 232, y: 486, w: 176, h: 48 },
    },
    ButtonSpec {
        id: ControlId::TogglePrivacy,
        label: "Privacy: Off",
        rect: PixelRect { x: 420, y: 486, w: 176, h: 48 },
    },
    ButtonSpec {
        id: ControlId::ToggleAutostart,
        label: "Autostart: ON",
        rect: PixelRect { x: 608, y: 486, w: 180, h: 48 },
    },
    ButtonSpec {
        id: ControlId::ToggleFaceViewer,
        label: "Face Eyes: ON",
        rect: PixelRect { x: 800, y: 486, w: 180, h: 48 },
    },
];

// Listener backend row on Appearance tab (y = 550..598, aligned with columns above).
const BACKEND_LABEL_RECT: PixelRect = PixelRect { x: 44, y: 558, w: 364, h: 36 };
const BACKEND_BUTTONS: [ButtonSpec; 3] = [
    ButtonSpec {
        id: ControlId::BackendAuto,
        label: "Auto",
        rect: PixelRect { x: 420, y: 550, w: 176, h: 48 },
    },
    ButtonSpec {
        id: ControlId::BackendWinRt,
        label: "WinRT",
        rect: PixelRect { x: 608, y: 550, w: 180, h: 48 },
    },
    ButtonSpec {
        id: ControlId::BackendWpnDb,
        label: "WpnDB",
        rect: PixelRect { x: 800, y: 550, w: 180, h: 48 },
    },
];

// Persistent footer bar (y = 626..696).
const FOOTER_BUTTONS: [ButtonSpec; 5] = [
    ButtonSpec {
        id: ControlId::FooterPreview,
        label: "Preview: ON",
        rect: PixelRect { x: 44, y: 636, w: 176, h: 48 },
    },
    ButtonSpec {
        id: ControlId::FooterRevert,
        label: "Revert",
        rect: PixelRect { x: 452, y: 636, w: 120, h: 48 },
    },
    ButtonSpec {
        id: ControlId::FooterDefaults,
        label: "Defaults",
        rect: PixelRect { x: 584, y: 636, w: 132, h: 48 },
    },
    ButtonSpec {
        id: ControlId::FooterApply,
        label: "Apply",
        rect: PixelRect { x: 728, y: 636, w: 120, h: 48 },
    },
    ButtonSpec {
        id: ControlId::FooterSave,
        label: "Save",
        rect: PixelRect { x: 860, y: 636, w: 120, h: 48 },
    },
];

const STATUS_BADGE_RECT: PixelRect = PixelRect { x: 566, y: 24, w: 414, h: 42 };
const STATUS_DOT_RECT: PixelRect = PixelRect { x: 48, y: 36, w: 14, h: 14 };
const STATUS_TEXT_RECT: PixelRect = PixelRect { x: 70, y: 24, w: 360, h: 36 };
const TITLE_TEXT_RECT: PixelRect = PixelRect { x: 44, y: 20, w: 420, h: 44 };
const SUBTITLE_TEXT_RECT: PixelRect = PixelRect { x: 44, y: 58, w: 508, h: 26 };

/// Actions returned by [`DashboardState::handle_event`] to drive minimal reactive updates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DashboardAction {
    /// Pose/width/opacity/curvature changed in `staged` (zero notif card re-render needed).
    pub preview_xform_changed: bool,
    /// Rasterized visual appearance changed in `staged` (`text_scale`, `sharpen_strength`, etc.).
    pub preview_visual_changed: bool,
    /// `Preview` toggle flipped ON/OFF.
    pub preview_toggled: bool,
    /// User clicked `Play Full Preview` / `Stop Preview` on the Animation tab.
    pub animation_preview_toggled: bool,
    /// User clicked `Check Now` on the Updates tab.
    pub update_check_requested: bool,
    /// User clicked `Install & Restart` on the Updates tab.
    pub update_install_requested: bool,
    /// User released a slider after changing distance or GUI width (defer HMD PPD resize until up).
    pub hmd_resize_pending: bool,
    /// User clicked `Apply` (promote `staged` -> `active` in memory, zero disk write).
    pub apply_requested: bool,
    /// User clicked `Save` (promote `staged` -> `active` AND write RON atomically).
    pub save_requested: bool,
    /// User clicked `Revert` (restore `staged` <- `saved`).
    pub revert_requested: bool,
    /// Re-render and submit the dashboard overlay image once.
    pub should_render_dashboard: bool,
}

/// Lightweight, always-resident dashboard interaction state (plus `staged` `AppConfig` draft).
///
/// Never allocates pixel buffers and never writes to disk automatically.
#[derive(Debug, Clone)]
pub struct DashboardState {
    pub active: bool,
    pub tab: DashboardTab,
    pub preview_enabled: bool,
    /// Whether the Animation tab is currently playing back a full In -> Hold -> Out preview.
    pub animation_preview_playing: bool,
    pub last_save_error: bool,
    pub staged: AppConfig,
    /// Live OS notification backend availability & active fallback status.
    pub backend_status: BackendStatus,
    /// Live GitHub Releases auto-updater status displayed on the Updates tab.
    pub update_status: UpdateStatus,
    update_status_rev: u64,
    hovered: Option<ControlId>,
    dragging: Option<ControlId>,
    hmd_resize_dirty: bool,
    needs_render: bool,
}

impl DashboardState {
    pub fn new(initial: &AppConfig) -> Self {
        Self {
            active: false,
            tab: DashboardTab::Placement,
            preview_enabled: true,
            animation_preview_playing: false,
            last_save_error: false,
            staged: initial.clone(),
            backend_status: BackendStatus::default(),
            update_status: if initial.updates.enabled {
                UpdateStatus::Idle
            } else {
                UpdateStatus::Disabled
            },
            update_status_rev: next_update_status_rev(),
            hovered: None,
            dragging: None,
            hmd_resize_dirty: false,
            needs_render: true,
        }
    }

    /// Update the `Play Full Preview` / `Stop Preview` indicator cleanly from `NotificationApp`.
    pub fn set_animation_preview_playing(&mut self, playing: bool) {
        if self.animation_preview_playing != playing {
            self.animation_preview_playing = playing;
            if self.active && self.tab == DashboardTab::Animation {
                self.needs_render = true;
            }
        }
    }

    /// Sync live OS listener backend availability and active/fallback status into the UI.
    /// Returns `true` if status changed; marks `needs_render` only while the Appearance tab is active
    /// (tab entry / switching already forces a full redraw).
    pub fn set_backend_status(&mut self, status: BackendStatus) -> bool {
        if self.backend_status == status {
            return false;
        }
        self.backend_status = status;
        if self.active && self.tab == DashboardTab::Appearance {
            self.needs_render = true;
        }
        true
    }

    /// Sync live GitHub Releases updater status into the Updates tab.
    pub fn set_update_status(&mut self, status: UpdateStatus) -> bool {
        if self.update_status == status {
            return false;
        }
        self.update_status = status;
        self.update_status_rev = next_update_status_rev();
        if self.active && self.tab == DashboardTab::Updates {
            self.needs_render = true;
        }
        true
    }

    /// Whether `id` is currently interactive (unavailable backends & busy/disabled update buttons
    /// render gray & are non-selectable).
    pub fn is_control_enabled(&self, id: ControlId) -> bool {
        match id {
            ControlId::BackendAuto => {
                self.backend_status.winrt_available || self.backend_status.wpndb_available
            }
            ControlId::BackendWinRt => self.backend_status.winrt_available,
            ControlId::BackendWpnDb => self.backend_status.wpndb_available,
            ControlId::UpdateSameStartup | ControlId::UpdateNextStartup => {
                self.staged.updates.enabled
            }
            ControlId::UpdateCheckNow => !self.update_status.is_busy(),
            ControlId::UpdateInstallNow => {
                self.update_status.can_install() && !self.update_status.is_busy()
            }
            _ => true,
        }
    }

    pub fn hovered(&self) -> Option<ControlId> {
        self.hovered
    }

    pub fn dragging(&self) -> Option<ControlId> {
        self.dragging
    }

    pub fn mark_dirty(&mut self) {
        self.needs_render = true;
    }

    pub fn take_needs_render(&mut self) -> bool {
        std::mem::replace(&mut self.needs_render, false)
    }

    /// Compute the unambiguous footer persistence banner from actual config equality.
    pub fn status(&self, active: &AppConfig, saved: &AppConfig) -> PersistenceStatus {
        if self.last_save_error {
            PersistenceStatus::SaveFailed
        } else if !configs_match(&self.staged, active) {
            PersistenceStatus::UnappliedAndUnsaved
        } else if !configs_match(active, saved) {
            PersistenceStatus::AppliedNotSaved
        } else {
            PersistenceStatus::Saved
        }
    }

    /// Reset transient pointer/hover state on tab exit without discarding `staged` draft edits.
    pub fn on_leave_tab(&mut self) {
        self.active = false;
        self.hovered = None;
        self.dragging = None;
        self.hmd_resize_dirty = false;
    }

    pub fn on_enter_tab(&mut self) {
        self.active = true;
        self.hovered = None;
        self.dragging = None;
        self.needs_render = true;
    }

    /// Process one pointer event strictly reactively.
    pub fn handle_event(&mut self, event: DashboardEvent) -> DashboardAction {
        let mut action = DashboardAction::default();

        match event {
            DashboardEvent::Shown => {
                self.on_enter_tab();
                action.should_render_dashboard = true;
            }
            DashboardEvent::Hidden => {
                self.on_leave_tab();
            }
            DashboardEvent::PointerLeave => {
                if self.dragging.take().is_some() {
                    if self.hmd_resize_dirty {
                        self.hmd_resize_dirty = false;
                        if self.staged.overlay.auto_match_hmd_ppd {
                            action.hmd_resize_pending = true;
                        }
                    }
                    self.needs_render = true;
                }
            }
            DashboardEvent::PointerMove { x, .. } => {
                // Intentionally skip hover-only redraws: SteamVR's `SetOverlayRaw` clears
                // the single dashboard texture for ~50 ms on every upload, and SteamVR
                // already renders its own laser cursor dot on the panel.
                if let Some(drag_id) = self.dragging {
                    self.apply_slider_drag(drag_id, x, &mut action);
                }
            }
            DashboardEvent::PointerDown { x, y } => {
                // Always clear any stale drag state if a prior PointerUp/PointerLeave was dropped.
                if self.dragging.take().is_some() {
                    if self.hmd_resize_dirty {
                        self.hmd_resize_dirty = false;
                        if self.staged.overlay.auto_match_hmd_ppd {
                            action.hmd_resize_pending = true;
                        }
                    }
                    self.needs_render = true;
                }
                let hit = self.hit_test(x, y);
                if let Some(id) = hit {
                    if is_slider(id) {
                        self.dragging = Some(id);
                        self.needs_render = true;
                        self.apply_slider_drag(id, x, &mut action);
                    } else {
                        self.activate_button(id, &mut action);
                    }
                }
            }
            DashboardEvent::PointerUp { .. } => {
                if self.dragging.take().is_some() {
                    if self.hmd_resize_dirty {
                        self.hmd_resize_dirty = false;
                        if self.staged.overlay.auto_match_hmd_ppd {
                            action.hmd_resize_pending = true;
                        }
                    }
                    self.needs_render = true;
                }
            }
        }

        if self.needs_render {
            action.should_render_dashboard = true;
        }
        action
    }

    fn hit_test(&self, x: f32, y: f32) -> Option<ControlId> {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        if contains_f32(TAB_PLACEMENT_BTN.rect, x, y) {
            return Some(ControlId::TabPlacement);
        }
        if contains_f32(TAB_APPEARANCE_BTN.rect, x, y) {
            return Some(ControlId::TabAppearance);
        }
        if contains_f32(TAB_ANIMATION_BTN.rect, x, y) {
            return Some(ControlId::TabAnimation);
        }
        if contains_f32(TAB_UPDATES_BTN.rect, x, y) {
            return Some(ControlId::TabUpdates);
        }
        for btn in FOOTER_BUTTONS {
            if contains_f32(btn.rect, x, y) {
                return Some(btn.id);
            }
        }
        match self.tab {
            DashboardTab::Placement => {
                for s in PLACEMENT_SLIDERS {
                    if contains_f32(s.hit_rect, x, y) {
                        return Some(s.id);
                    }
                }
                for btn in PLACEMENT_PRESETS {
                    if contains_f32(btn.rect, x, y) {
                        return Some(btn.id);
                    }
                }
            }
            DashboardTab::Appearance => {
                for s in APPEARANCE_SLIDERS {
                    if contains_f32(s.hit_rect, x, y) {
                        return Some(s.id);
                    }
                }
                for btn in APPEARANCE_TOGGLES {
                    if contains_f32(btn.rect, x, y) {
                        return Some(btn.id);
                    }
                }
                for btn in BACKEND_BUTTONS {
                    if contains_f32(btn.rect, x, y) {
                        return self.is_control_enabled(btn.id).then_some(btn.id);
                    }
                }
            }
            DashboardTab::Animation => {
                for s in ANIMATION_SLIDERS {
                    if contains_f32(s.hit_rect, x, y) {
                        return Some(s.id);
                    }
                }
                for btn in ANIM_STYLE_BUTTONS {
                    if contains_f32(btn.rect, x, y) {
                        return Some(btn.id);
                    }
                }
                if contains_f32(ANIM_PREVIEW_BTN.rect, x, y) {
                    return Some(ControlId::AnimPreviewPlay);
                }
            }
            DashboardTab::Updates => {
                for btn in UPDATE_BUTTONS {
                    if contains_f32(btn.rect, x, y) {
                        return self.is_control_enabled(btn.id).then_some(btn.id);
                    }
                }
            }
        }
        None
    }

    fn apply_slider_drag(&mut self, id: ControlId, x: f32, action: &mut DashboardAction) {
        if !x.is_finite() {
            return;
        }
        let Some(spec) = slider_spec(id) else {
            return;
        };
        let t = ((x - spec.track_rect.x as f32) / spec.track_rect.w as f32).clamp(0.0, 1.0);
        let raw = spec.min + t * (spec.max - spec.min);
        let snapped = snap_value(raw, spec.min, spec.max, spec.step);
        if !snapped.is_finite() {
            return;
        }
        let current = read_slider_value(&self.staged, id);
        if (snapped - current).abs() < 1e-4 {
            return;
        }
        write_slider_value(&mut self.staged, id, snapped);
        self.last_save_error = false;
        self.needs_render = true;

        match id {
            ControlId::SliderPitch | ControlId::SliderYaw => {
                // Manual tilt/yaw override turns off auto-face so it never fights the user.
                self.staged.overlay.face_viewer = false;
                action.preview_xform_changed = true;
            }
            ControlId::SliderCurvature => {
                action.preview_xform_changed = true;
                if self.staged.overlay.auto_match_hmd_ppd {
                    self.hmd_resize_dirty = true;
                }
            }
            ControlId::SliderPosX
            | ControlId::SliderPosY
            | ControlId::SliderDistance => {
                if self.staged.overlay.face_viewer {
                    let (p, y) = crate::vr::look_at_eye_angles(self.staged.overlay.position_meters);
                    self.staged.overlay.pitch_deg = p;
                    self.staged.overlay.yaw_deg = y;
                }
                action.preview_xform_changed = true;
                if self.staged.overlay.auto_match_hmd_ppd {
                    self.hmd_resize_dirty = true;
                }
            }
            ControlId::SliderGuiWidth => {
                action.preview_xform_changed = true;
                if self.staged.overlay.auto_match_hmd_ppd {
                    self.hmd_resize_dirty = true;
                }
            }
            ControlId::SliderOpacity => {
                action.preview_xform_changed = true;
            }
            ControlId::SliderTextScale | ControlId::SliderSharpness => {
                action.preview_visual_changed = true;
            }
            ControlId::SliderDuration | ControlId::SliderFadeIn | ControlId::SliderFadeOut => {}
            _ => {}
        }
    }

    fn activate_button(&mut self, id: ControlId, action: &mut DashboardAction) {
        if !self.is_control_enabled(id) {
            return;
        }
        match id {
            ControlId::TabPlacement => {
                if self.tab != DashboardTab::Placement {
                    self.tab = DashboardTab::Placement;
                    self.needs_render = true;
                }
            }
            ControlId::TabAppearance => {
                if self.tab != DashboardTab::Appearance {
                    self.tab = DashboardTab::Appearance;
                    self.needs_render = true;
                }
            }
            ControlId::TabAnimation => {
                if self.tab != DashboardTab::Animation {
                    self.tab = DashboardTab::Animation;
                    self.needs_render = true;
                }
            }
            ControlId::TabUpdates => {
                if self.tab != DashboardTab::Updates {
                    self.tab = DashboardTab::Updates;
                    self.needs_render = true;
                }
            }
            ControlId::UpdateAutoOn => {
                if !self.staged.updates.enabled {
                    self.staged.updates.enabled = true;
                    self.last_save_error = false;
                    self.needs_render = true;
                }
            }
            ControlId::UpdateAutoOff => {
                if self.staged.updates.enabled {
                    self.staged.updates.enabled = false;
                    self.last_save_error = false;
                    self.needs_render = true;
                }
            }
            ControlId::UpdateSameStartup => {
                if self.staged.updates.install_timing != UpdateInstallTiming::SameStartup {
                    self.staged.updates.install_timing = UpdateInstallTiming::SameStartup;
                    self.last_save_error = false;
                    self.needs_render = true;
                }
            }
            ControlId::UpdateNextStartup => {
                if self.staged.updates.install_timing != UpdateInstallTiming::NextStartup {
                    self.staged.updates.install_timing = UpdateInstallTiming::NextStartup;
                    self.last_save_error = false;
                    self.needs_render = true;
                }
            }
            ControlId::UpdateCheckNow => {
                action.update_check_requested = true;
                self.needs_render = true;
            }
            ControlId::UpdateInstallNow => {
                action.update_install_requested = true;
                self.needs_render = true;
            }
            ControlId::AnimEntryFade => {
                if self.staged.overlay.entry_animation != TransitionStyle::Fade {
                    self.staged.overlay.entry_animation = TransitionStyle::Fade;
                    self.last_save_error = false;
                    self.needs_render = true;
                }
            }
            ControlId::AnimEntryPop => {
                if self.staged.overlay.entry_animation != TransitionStyle::Pop {
                    self.staged.overlay.entry_animation = TransitionStyle::Pop;
                    self.last_save_error = false;
                    self.needs_render = true;
                }
            }
            ControlId::AnimExitFade => {
                if self.staged.overlay.exit_animation != TransitionStyle::Fade {
                    self.staged.overlay.exit_animation = TransitionStyle::Fade;
                    self.last_save_error = false;
                    self.needs_render = true;
                }
            }
            ControlId::AnimExitPop => {
                if self.staged.overlay.exit_animation != TransitionStyle::Pop {
                    self.staged.overlay.exit_animation = TransitionStyle::Pop;
                    self.last_save_error = false;
                    self.needs_render = true;
                }
            }
            ControlId::AnimQueuedFade => {
                if self.staged.overlay.queued_transition != TransitionStyle::Fade {
                    self.staged.overlay.queued_transition = TransitionStyle::Fade;
                    self.last_save_error = false;
                    self.needs_render = true;
                }
            }
            ControlId::AnimQueuedPop => {
                if self.staged.overlay.queued_transition != TransitionStyle::Pop {
                    self.staged.overlay.queued_transition = TransitionStyle::Pop;
                    self.last_save_error = false;
                    self.needs_render = true;
                }
            }
            ControlId::AnimPreviewPlay => {
                self.needs_render = true;
                action.animation_preview_toggled = true;
            }
            ControlId::PresetTop => {
                self.staged.overlay.position_meters = [0.0, 0.02, -0.85];
                self.staged.overlay.pitch_deg = 1.0;
                self.staged.overlay.yaw_deg = 0.0;
                self.last_save_error = false;
                self.needs_render = true;
                action.preview_xform_changed = true;
                if self.staged.overlay.auto_match_hmd_ppd {
                    action.hmd_resize_pending = true;
                }
            }
            ControlId::PresetCenter => {
                self.staged.overlay.position_meters = [0.0, -0.20, -0.85];
                self.staged.overlay.pitch_deg = -13.0;
                self.staged.overlay.yaw_deg = 0.0;
                self.last_save_error = false;
                self.needs_render = true;
                action.preview_xform_changed = true;
                if self.staged.overlay.auto_match_hmd_ppd {
                    action.hmd_resize_pending = true;
                }
            }
            ControlId::PresetBottom => {
                self.staged.overlay.position_meters = [0.0, -0.38, -0.85];
                self.staged.overlay.pitch_deg = -24.0;
                self.staged.overlay.yaw_deg = 0.0;
                self.last_save_error = false;
                self.needs_render = true;
                action.preview_xform_changed = true;
                if self.staged.overlay.auto_match_hmd_ppd {
                    action.hmd_resize_pending = true;
                }
            }
            ControlId::PresetBottomLeft => {
                self.staged.overlay.position_meters = [-0.34, -0.34, -0.88];
                self.staged.overlay.pitch_deg = -20.0;
                self.staged.overlay.yaw_deg = 21.0;
                self.last_save_error = false;
                self.needs_render = true;
                action.preview_xform_changed = true;
                if self.staged.overlay.auto_match_hmd_ppd {
                    action.hmd_resize_pending = true;
                }
            }
            ControlId::PresetBottomRight => {
                self.staged.overlay.position_meters = [0.34, -0.34, -0.88];
                self.staged.overlay.pitch_deg = -20.0;
                self.staged.overlay.yaw_deg = -21.0;
                self.last_save_error = false;
                self.needs_render = true;
                action.preview_xform_changed = true;
                if self.staged.overlay.auto_match_hmd_ppd {
                    action.hmd_resize_pending = true;
                }
            }
            ControlId::ToggleAutoPpd => {
                self.staged.overlay.auto_match_hmd_ppd = !self.staged.overlay.auto_match_hmd_ppd;
                self.last_save_error = false;
                self.needs_render = true;
                action.hmd_resize_pending = true;
                action.preview_visual_changed = true;
            }
            ControlId::ToggleDnd => {
                self.staged.behavior.do_not_disturb = !self.staged.behavior.do_not_disturb;
                self.last_save_error = false;
                self.needs_render = true;
            }
            ControlId::TogglePrivacy => {
                self.staged.behavior.privacy_mode = match self.staged.behavior.privacy_mode {
                    PrivacyMode::Off => PrivacyMode::HideBody,
                    PrivacyMode::HideBody => PrivacyMode::HideTitleAndBody,
                    PrivacyMode::HideTitleAndBody => PrivacyMode::Off,
                };
                self.last_save_error = false;
                self.needs_render = true;
            }
            ControlId::ToggleAutostart => {
                self.staged.behavior.autostart_with_steamvr =
                    !self.staged.behavior.autostart_with_steamvr;
                self.last_save_error = false;
                self.needs_render = true;
            }
            ControlId::ToggleFaceViewer => {
                self.staged.overlay.face_viewer = !self.staged.overlay.face_viewer;
                if self.staged.overlay.face_viewer {
                    let (p, y) = crate::vr::look_at_eye_angles(self.staged.overlay.position_meters);
                    self.staged.overlay.pitch_deg = p;
                    self.staged.overlay.yaw_deg = y;
                    action.preview_xform_changed = true;
                }
                self.last_save_error = false;
                self.needs_render = true;
            }
            ControlId::BackendAuto | ControlId::BackendWinRt | ControlId::BackendWpnDb => {
                let next = match id {
                    ControlId::BackendAuto => ListenerBackendMode::Auto,
                    ControlId::BackendWinRt => ListenerBackendMode::WinRt,
                    ControlId::BackendWpnDb => ListenerBackendMode::WpnDb,
                    _ => unreachable!(),
                };
                if self.staged.behavior.listener_backend != next {
                    self.staged.behavior.listener_backend = next;
                    self.last_save_error = false;
                    self.needs_render = true;
                }
            }
            ControlId::FooterPreview => {
                self.preview_enabled = !self.preview_enabled;
                self.needs_render = true;
                action.preview_toggled = true;
            }
            ControlId::FooterRevert => {
                self.last_save_error = false;
                self.needs_render = true;
                action.revert_requested = true;
            }
            ControlId::FooterDefaults => {
                let defaults = AppConfig::default().validated();
                self.staged.overlay = defaults.overlay;
                self.staged.behavior.display_duration_ms = defaults.behavior.display_duration_ms;
                self.staged.behavior.do_not_disturb = defaults.behavior.do_not_disturb;
                self.staged.behavior.privacy_mode = defaults.behavior.privacy_mode;
                self.staged.behavior.autostart_with_steamvr =
                    defaults.behavior.autostart_with_steamvr;
                self.staged.behavior.listener_backend = defaults.behavior.listener_backend;
                self.staged.updates = defaults.updates;
                self.last_save_error = false;
                self.needs_render = true;
                action.preview_xform_changed = true;
                action.preview_visual_changed = true;
                if self.staged.overlay.auto_match_hmd_ppd {
                    action.hmd_resize_pending = true;
                }
            }
            ControlId::FooterApply => {
                self.last_save_error = false;
                self.needs_render = true;
                action.apply_requested = true;
            }
            ControlId::FooterSave => {
                self.last_save_error = false;
                self.needs_render = true;
                action.save_requested = true;
            }
            _ => {}
        }
    }
}

#[inline]
fn contains_f32(r: PixelRect, x: f32, y: f32) -> bool {
    x >= r.x as f32 && x <= (r.x + r.w) as f32 && y >= r.y as f32 && y <= (r.y + r.h) as f32
}

#[inline]
fn is_slider(id: ControlId) -> bool {
    matches!(
        id,
        ControlId::SliderPosX
            | ControlId::SliderPosY
            | ControlId::SliderDistance
            | ControlId::SliderPitch
            | ControlId::SliderYaw
            | ControlId::SliderGuiWidth
            | ControlId::SliderTextScale
            | ControlId::SliderOpacity
            | ControlId::SliderCurvature
            | ControlId::SliderSharpness
            | ControlId::SliderFadeIn
            | ControlId::SliderFadeOut
            | ControlId::SliderDuration
    )
}

fn slider_spec(id: ControlId) -> Option<&'static SliderSpec> {
    PLACEMENT_SLIDERS
        .iter()
        .chain(APPEARANCE_SLIDERS.iter())
        .chain(ANIMATION_SLIDERS.iter())
        .find(|s| s.id == id)
}

#[inline]
fn snap_value(raw: f32, min: f32, max: f32, step: f32) -> f32 {
    let min_d = f64::from(min);
    let max_d = f64::from(max);
    let step_d = f64::from(step);
    let steps = ((f64::from(raw) - min_d) / step_d).round();
    let snapped = (min_d + steps * step_d).clamp(min_d, max_d);
    // Round to 4 decimals in f64 to eliminate binary-float residue (e.g. `1.1500001 != 1.15`).
    ((snapped * 10_000.0).round() / 10_000.0) as f32
}

fn read_slider_value(cfg: &AppConfig, id: ControlId) -> f32 {
    match id {
        ControlId::SliderPosX => cfg.overlay.position_meters[0],
        ControlId::SliderPosY => cfg.overlay.position_meters[1],
        ControlId::SliderDistance => (-cfg.overlay.position_meters[2]).clamp(0.50, 3.00),
        ControlId::SliderPitch => cfg.overlay.pitch_deg,
        ControlId::SliderYaw => cfg.overlay.yaw_deg,
        ControlId::SliderGuiWidth => cfg.overlay.physical_width_meters,
        ControlId::SliderTextScale => cfg.overlay.text_scale,
        ControlId::SliderOpacity => cfg.overlay.opacity,
        ControlId::SliderCurvature => cfg.overlay.curvature,
        ControlId::SliderSharpness => cfg.overlay.sharpen_strength,
        ControlId::SliderFadeIn => cfg.overlay.fade_in_ms as f32,
        ControlId::SliderFadeOut => cfg.overlay.fade_out_ms as f32,
        ControlId::SliderDuration => (cfg.behavior.display_duration_ms as f32) / 1000.0,
        _ => 0.0,
    }
}

fn write_slider_value(cfg: &mut AppConfig, id: ControlId, val: f32) {
    match id {
        ControlId::SliderPosX => cfg.overlay.position_meters[0] = val,
        ControlId::SliderPosY => cfg.overlay.position_meters[1] = val,
        ControlId::SliderDistance => cfg.overlay.position_meters[2] = -val,
        ControlId::SliderPitch => cfg.overlay.pitch_deg = val,
        ControlId::SliderYaw => cfg.overlay.yaw_deg = val,
        ControlId::SliderGuiWidth => cfg.overlay.physical_width_meters = val,
        ControlId::SliderTextScale => cfg.overlay.text_scale = val,
        ControlId::SliderOpacity => cfg.overlay.opacity = val,
        ControlId::SliderCurvature => cfg.overlay.curvature = val,
        ControlId::SliderSharpness => cfg.overlay.sharpen_strength = val,
        ControlId::SliderFadeIn => cfg.overlay.fade_in_ms = val.round().clamp(0.0, 1000.0) as u32,
        ControlId::SliderFadeOut => cfg.overlay.fade_out_ms = val.round().clamp(0.0, 1000.0) as u32,
        ControlId::SliderDuration => {
            cfg.behavior.display_duration_ms = (val * 1000.0).round() as u64;
        }
        _ => {}
    }
}

fn format_slider_value_into(id: ControlId, val: f32, out: &mut String) {
    out.clear();
    match id {
        ControlId::SliderPosX | ControlId::SliderPosY => {
            let _ = write!(out, "{val:+.2} m");
        }
        ControlId::SliderDistance | ControlId::SliderGuiWidth => {
            let _ = write!(out, "{val:.2} m");
        }
        ControlId::SliderPitch | ControlId::SliderYaw => {
            let _ = write!(out, "{val:+.0}°");
        }
        ControlId::SliderTextScale => {
            let _ = write!(out, "{val:.2}×");
        }
        ControlId::SliderOpacity => {
            let pct = (val * 100.0).round() as i32;
            let _ = write!(out, "{pct}%");
        }
        ControlId::SliderCurvature | ControlId::SliderSharpness => {
            let _ = write!(out, "{val:.2}");
        }
        ControlId::SliderFadeIn | ControlId::SliderFadeOut => {
            let ms = val.round() as u32;
            let _ = write!(out, "{ms} ms");
        }
        ControlId::SliderDuration => {
            let _ = write!(out, "{val:.1} s");
        }
        _ => {}
    }
}

/// Exact comparison of dashboard-editable settings (float tolerance avoids spurious mismatch).
pub fn configs_match(a: &AppConfig, b: &AppConfig) -> bool {
    let ao = &a.overlay;
    let bo = &b.overlay;
    let eq_f = |x: f32, y: f32| (x - y).abs() < 1e-4;
    ao.width_px == bo.width_px
        && ao.height_px == bo.height_px
        && eq_f(ao.physical_width_meters, bo.physical_width_meters)
        && eq_f(ao.position_meters[0], bo.position_meters[0])
        && eq_f(ao.position_meters[1], bo.position_meters[1])
        && eq_f(ao.position_meters[2], bo.position_meters[2])
        && ao.face_viewer == bo.face_viewer
        && eq_f(ao.pitch_deg, bo.pitch_deg)
        && eq_f(ao.yaw_deg, bo.yaw_deg)
        && eq_f(ao.curvature, bo.curvature)
        && eq_f(ao.opacity, bo.opacity)
        && eq_f(ao.corner_radius_px, bo.corner_radius_px)
        && ao.premultiplied_alpha == bo.premultiplied_alpha
        && ao.auto_match_hmd_ppd == bo.auto_match_hmd_ppd
        && eq_f(ao.ppd_oversample, bo.ppd_oversample)
        && eq_f(ao.sharpen_strength, bo.sharpen_strength)
        && eq_f(ao.text_scale, bo.text_scale)
        && ao.entry_animation == bo.entry_animation
        && ao.exit_animation == bo.exit_animation
        && ao.queued_transition == bo.queued_transition
        && ao.fade_in_ms == bo.fade_in_ms
        && ao.fade_out_ms == bo.fade_out_ms
        && a.behavior.display_duration_ms == b.behavior.display_duration_ms
        && a.behavior.do_not_disturb == b.behavior.do_not_disturb
        && a.behavior.privacy_mode == b.behavior.privacy_mode
        && a.behavior.autostart_with_steamvr == b.behavior.autostart_with_steamvr
        && a.behavior.listener_backend == b.behavior.listener_backend
        && a.updates == b.updates
}

/// Snapshot of the last rendered dashboard UI state so subsequent reactive updates compute
/// exact [`DamageRect`]s and skip untouched controls (zero `RenderWorld` churn, ~20x smaller blit).
#[derive(Debug, Clone, Copy)]
struct DashboardSnapshot {
    valid: bool,
    tab: DashboardTab,
    hovered: Option<ControlId>,
    dragging: Option<ControlId>,
    status: PersistenceStatus,
    target_res: (u32, u32),
    auto_ppd: bool,
    dnd: bool,
    privacy: PrivacyMode,
    autostart: bool,
    face_viewer: bool,
    listener_backend: ListenerBackendMode,
    active_backend_mode: ListenerBackendMode,
    backend_status: BackendStatus,
    entry_animation: TransitionStyle,
    exit_animation: TransitionStyle,
    queued_transition: TransitionStyle,
    animation_preview_playing: bool,
    updates_enabled: bool,
    update_timing: UpdateInstallTiming,
    update_status_rev: u64,
    preview_enabled: bool,
    unapplied: bool,
    unsaved: bool,
    save_error: bool,
    slider_vals: [f32; MAX_SLIDER_ROWS],
}

impl Default for DashboardSnapshot {
    fn default() -> Self {
        Self {
            valid: false,
            tab: DashboardTab::Placement,
            hovered: None,
            dragging: None,
            status: PersistenceStatus::Saved,
            target_res: (0, 0),
            auto_ppd: true,
            dnd: false,
            privacy: PrivacyMode::Off,
            autostart: true,
            face_viewer: true,
            listener_backend: ListenerBackendMode::Auto,
            active_backend_mode: ListenerBackendMode::Auto,
            backend_status: BackendStatus::default(),
            entry_animation: TransitionStyle::Fade,
            exit_animation: TransitionStyle::Pop,
            queued_transition: TransitionStyle::Fade,
            animation_preview_playing: false,
            updates_enabled: true,
            update_timing: UpdateInstallTiming::SameStartup,
            update_status_rev: 0,
            preview_enabled: true,
            unapplied: false,
            unsaved: false,
            save_error: false,
            slider_vals: [0.0; MAX_SLIDER_ROWS],
        }
    }
}

/// Lazy CPU-rendered SteamVR Dashboard settings surface (`1024×720` RGBA8).
///
/// Created ONLY while the user is actively looking at the `VR Notifications` dashboard tab
/// and dropped (`None`) immediately on exit (releasing ~8.7 MiB active renderer buffers).
pub struct DashboardRenderer {
    world: RenderWorld,
    textures: TexturePixelMirror,
    prepared_text: PreparedText,
    view: ViewData,

    // Persistent nodes updated in-place on reactive redraws.
    subtitle_run: TextRunHandle,
    status_dot_node: RenderNodeId,
    status_text_node: RenderNodeId,
    status_text_run: TextRunHandle,

    tab_nodes: [RenderNodeId; 4],
    slider_track_nodes: [RenderNodeId; MAX_SLIDER_ROWS],
    slider_fill_nodes: [RenderNodeId; MAX_SLIDER_ROWS],
    slider_thumb_nodes: [RenderNodeId; MAX_SLIDER_ROWS],
    slider_label_nodes: [RenderNodeId; MAX_SLIDER_ROWS],
    slider_value_nodes: [RenderNodeId; MAX_SLIDER_ROWS],
    slider_label_runs: [TextRunHandle; MAX_SLIDER_ROWS],
    slider_value_runs: [TextRunHandle; MAX_SLIDER_ROWS],

    sub_btn_nodes: [RenderNodeId; MAX_SUB_BUTTONS],
    sub_btn_text_nodes: [RenderNodeId; MAX_SUB_BUTTONS],
    sub_btn_runs: [TextRunHandle; MAX_SUB_BUTTONS],

    backend_label_node: RenderNodeId,
    backend_label_run: TextRunHandle,
    backend_btn_nodes: [RenderNodeId; 3],
    backend_btn_text_nodes: [RenderNodeId; 3],
    backend_btn_runs: [TextRunHandle; 3],

    anim_label_nodes: [RenderNodeId; 3],
    anim_btn_nodes: [RenderNodeId; 6],
    anim_btn_text_nodes: [RenderNodeId; 6],
    anim_preview_btn_node: RenderNodeId,
    anim_preview_btn_text_node: RenderNodeId,
    anim_preview_btn_run: TextRunHandle,
    anim_preview_hint_node: RenderNodeId,

    update_card_node: RenderNodeId,
    update_version_node: RenderNodeId,
    update_repo_node: RenderNodeId,
    update_dot_node: RenderNodeId,
    update_status_node: RenderNodeId,
    update_status_run: TextRunHandle,
    update_auto_label_node: RenderNodeId,
    update_timing_label_node: RenderNodeId,
    update_timing_hint_node: RenderNodeId,
    update_timing_hint_run: TextRunHandle,
    update_footnote_node: RenderNodeId,
    update_btn_nodes: [RenderNodeId; 6],
    update_btn_text_nodes: [RenderNodeId; 6],
    update_btn_runs: [TextRunHandle; 6],

    footer_btn_nodes: [RenderNodeId; 5],
    footer_btn_runs: [TextRunHandle; 5],

    // Preallocated pixel, damage-rect & formatting scratch buffers (zero per-render allocations).
    cpu_words: Vec<u32>,
    rgba_out: Vec<u8>,
    damage: Vec<DamageRect>,
    scratch_val: String,
    prev: DashboardSnapshot,
    premultiplied: bool,
}

impl Default for DashboardRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl DashboardRenderer {
    /// Construct a straight-alpha dashboard renderer (suitable for PNG export and previews).
    pub fn new() -> Self {
        Self::new_with_alpha(false)
    }

    /// Construct a dashboard renderer emitting either premultiplied RGBA8 (recommended for
    /// SteamVR mipmapped overlays with `IsPremultiplied = true`) or straight RGBA8.
    pub fn new_with_alpha(premultiplied: bool) -> Self {
        let mut world = RenderWorld::new();
        let pixel_count = (DASHBOARD_WIDTH as usize) * (DASHBOARD_HEIGHT as usize);

        // Background panel (hard-edged inside card; rounded AA corners applied in swizzle).
        let bg_rect = PixelRect {
            x: CARD_PAD,
            y: CARD_PAD,
            w: DASHBOARD_WIDTH - CARD_PAD * 2,
            h: DASHBOARD_HEIGHT - CARD_PAD * 2,
        };
        let bg_node = world.create_node(spatial_from_rect(bg_rect, true));
        world.set_panel(
            bg_node,
            PanelInstance {
                style: PanelStyle {
                    radius: PanelStyle::HARD_EDGE_RADIUS,
                    top_color: BG_TOP,
                    bottom_color: BG_BOTTOM,
                    state: VisualState::Unfocused,
                    border_top_sides: None,
                    border_bottom: None,
                },
                paint_key: PaintKey { order: 0, layer: 0 },
            },
        );

        // Title & subtitle.
        let title_node = world.create_node(spatial_from_rect(TITLE_TEXT_RECT, true));
        let title_run = world.create_text_run(Arc::from("Notipop-VR"));
        world.set_text(
            title_node,
            TextInstance {
                run: title_run,
                style: TextStyle {
                    font_size: 30.0,
                    color: TEXT_PRIMARY,
                    alignment: TextAlign::Left,
                },
                paint_key: PaintKey { order: 1, layer: 0 },
            },
        );
        let subtitle_node = world.create_node(spatial_from_rect(SUBTITLE_TEXT_RECT, true));
        let subtitle_run = world.create_text_run(Arc::from(
            "Headset-relative settings · Reactive CPU UI",
        ));
        world.set_text(
            subtitle_node,
            TextInstance {
                run: subtitle_run,
                style: TextStyle {
                    font_size: 16.0,
                    color: TEXT_MUTED,
                    alignment: TextAlign::Left,
                },
                paint_key: PaintKey { order: 2, layer: 0 },
            },
        );

        // Unambiguous persistence badge in top-right header.
        let badge_bg = STATUS_BADGE_RECT;
        let badge_node = world.create_node(spatial_from_rect(badge_bg, true));
        world.set_panel(
            badge_node,
            PanelInstance {
                style: PanelStyle {
                    radius: 21.0,
                    top_color: SURFACE_PANEL,
                    bottom_color: SURFACE_PANEL,
                    state: VisualState::Unfocused,
                    border_top_sides: Some(BORDER_SUBTLE),
                    border_bottom: Some(BORDER_SUBTLE),
                },
                paint_key: PaintKey { order: 3, layer: 0 },
            },
        );
        let status_dot_node = world.create_node(spatial_from_rect(
            PixelRect {
                x: badge_bg.x + 18,
                y: badge_bg.y + 14,
                w: STATUS_DOT_RECT.w,
                h: STATUS_DOT_RECT.h,
            },
            true,
        ));
        let status_text_node = world.create_node(spatial_from_rect(
            PixelRect {
                x: badge_bg.x + 40,
                y: badge_bg.y + 2,
                w: badge_bg.w - 52,
                h: STATUS_TEXT_RECT.h,
            },
            true,
        ));
        let status_text_run = world.create_text_run(Arc::from("Saved to disk"));

        // Horizontal divider lines (distinct PaintKey orders across all sibling nodes).
        let top_div = world.create_node(spatial_from_rect(
            PixelRect { x: 40, y: 150, w: DASHBOARD_WIDTH - 80, h: 2 },
            true,
        ));
        world.set_panel(top_div, solid_panel(DIVIDER_COLOR, 0.0, 10, None));
        let bot_div = world.create_node(spatial_from_rect(
            PixelRect { x: 40, y: 618, w: DASHBOARD_WIDTH - 80, h: 2 },
            true,
        ));
        world.set_panel(bot_div, solid_panel(DIVIDER_COLOR, 0.0, 11, None));

        // Tabs.
        let tab_nodes = [
            create_button_node(&mut world, TAB_PLACEMENT_BTN, 20),
            create_button_node(&mut world, TAB_APPEARANCE_BTN, 24),
            create_button_node(&mut world, TAB_ANIMATION_BTN, 28),
            create_button_node(&mut world, TAB_UPDATES_BTN, 32),
        ];

        // Slider rows (max 6 slots reused cleanly across both tabs).
        let slider_track_nodes = std::array::from_fn(|_| {
            world.create_node(spatial_from_rect(PixelRect { x: 0, y: 0, w: 10, h: 10 }, false))
        });
        let slider_fill_nodes = std::array::from_fn(|_| {
            world.create_node(spatial_from_rect(PixelRect { x: 0, y: 0, w: 10, h: 10 }, false))
        });
        let slider_thumb_nodes = std::array::from_fn(|_| {
            world.create_node(spatial_from_rect(PixelRect { x: 0, y: 0, w: 24, h: 24 }, false))
        });
        let slider_label_nodes = std::array::from_fn(|_| {
            world.create_node(spatial_from_rect(PixelRect { x: 0, y: 0, w: 100, h: 32 }, false))
        });
        let slider_value_nodes = std::array::from_fn(|_| {
            world.create_node(spatial_from_rect(PixelRect { x: 0, y: 0, w: 100, h: 32 }, false))
        });
        let slider_label_runs = std::array::from_fn(|i| {
            let run = world.create_text_run(Arc::from(""));
            world.set_text(
                slider_label_nodes[i],
                TextInstance {
                    run,
                    style: TextStyle {
                        font_size: 23.0,
                        color: TEXT_PRIMARY,
                        alignment: TextAlign::Left,
                    },
                    paint_key: PaintKey { order: 120 + i as u64, layer: 0 },
                },
            );
            run
        });
        let slider_value_runs = std::array::from_fn(|i| {
            let run = world.create_text_run(Arc::from(""));
            world.set_text(
                slider_value_nodes[i],
                TextInstance {
                    run,
                    style: TextStyle {
                        font_size: 22.0,
                        color: TEXT_ACCENT,
                        alignment: TextAlign::Right,
                    },
                    paint_key: PaintKey { order: 140 + i as u64, layer: 0 },
                },
            );
            run
        });

        // Sub-buttons (5 preset buttons on Placement tab, 5 toggle buttons on Appearance tab).
        let sub_btn_nodes = std::array::from_fn(|_| {
            world.create_node(spatial_from_rect(PixelRect { x: 0, y: 0, w: 100, h: 44 }, false))
        });
        let sub_btn_text_nodes = std::array::from_fn(|_| {
            world.create_node(spatial_from_rect(PixelRect { x: 0, y: 0, w: 100, h: 32 }, false))
        });
        let sub_btn_runs = std::array::from_fn(|i| {
            let run = world.create_text_run(Arc::from(""));
            world.set_text(
                sub_btn_text_nodes[i],
                TextInstance {
                    run,
                    style: TextStyle {
                        font_size: 18.0,
                        color: TEXT_PRIMARY,
                        alignment: TextAlign::Center,
                    },
                    paint_key: PaintKey { order: 180 + i as u64, layer: 0 },
                },
            );
            run
        });

        // Listener backend selector row (Appearance tab only).
        let backend_label_node =
            world.create_node(spatial_from_rect(BACKEND_LABEL_RECT, false));
        let backend_label_run = world.create_text_run(Arc::from("Listener"));
        let backend_btn_nodes: [RenderNodeId; 3] = std::array::from_fn(|i| {
            world.create_node(spatial_from_rect(BACKEND_BUTTONS[i].rect, false))
        });
        let backend_btn_text_nodes: [RenderNodeId; 3] = std::array::from_fn(|i| {
            let r = BACKEND_BUTTONS[i].rect;
            world.create_node(spatial_from_rect(
                PixelRect {
                    x: r.x + 8,
                    y: r.y + 4,
                    w: r.w - 16,
                    h: r.h - 14,
                },
                false,
            ))
        });
        let backend_btn_runs: [TextRunHandle; 3] = std::array::from_fn(|i| {
            world.create_text_run(Arc::from(BACKEND_BUTTONS[i].label))
        });

        // Animation tab style selector rows & full-animation preview button.
        let anim_label_nodes: [RenderNodeId; 3] = std::array::from_fn(|i| {
            let (label, rect) = ANIM_STYLE_LABELS[i];
            let node = world.create_node(spatial_from_rect(rect, false));
            let run = world.create_text_run(Arc::from(label));
            world.set_text(
                node,
                TextInstance {
                    run,
                    style: TextStyle {
                        font_size: 22.0,
                        color: TEXT_PRIMARY,
                        alignment: TextAlign::Left,
                    },
                    paint_key: PaintKey { order: 205 + i as u64, layer: 0 },
                },
            );
            node
        });
        let anim_btn_nodes: [RenderNodeId; 6] = std::array::from_fn(|i| {
            world.create_node(spatial_from_rect(ANIM_STYLE_BUTTONS[i].rect, false))
        });
        let anim_btn_text_nodes: [RenderNodeId; 6] = std::array::from_fn(|i| {
            let r = ANIM_STYLE_BUTTONS[i].rect;
            let node = world.create_node(spatial_from_rect(
                PixelRect {
                    x: r.x + 8,
                    y: r.y + 4,
                    w: r.w - 16,
                    h: r.h - 14,
                },
                false,
            ));
            let run = world.create_text_run(Arc::from(ANIM_STYLE_BUTTONS[i].label));
            world.set_text(
                node,
                TextInstance {
                    run,
                    style: TextStyle {
                        font_size: 19.0,
                        color: TEXT_PRIMARY,
                        alignment: TextAlign::Center,
                    },
                    paint_key: PaintKey { order: 215 + i as u64, layer: 0 },
                },
            );
            node
        });
        let anim_preview_btn_node =
            world.create_node(spatial_from_rect(ANIM_PREVIEW_BTN.rect, false));
        let anim_preview_btn_text_node = world.create_node(spatial_from_rect(
            PixelRect {
                x: ANIM_PREVIEW_BTN.rect.x + 8,
                y: ANIM_PREVIEW_BTN.rect.y + 4,
                w: ANIM_PREVIEW_BTN.rect.w - 16,
                h: ANIM_PREVIEW_BTN.rect.h - 14,
            },
            false,
        ));
        let anim_preview_btn_run = world.create_text_run(Arc::from(ANIM_PREVIEW_BTN.label));
        world.set_text(
            anim_preview_btn_text_node,
            TextInstance {
                run: anim_preview_btn_run,
                style: TextStyle {
                    font_size: 20.0,
                    color: TEXT_PRIMARY,
                    alignment: TextAlign::Center,
                },
                paint_key: PaintKey { order: 224, layer: 0 },
            },
        );
        let anim_preview_hint_node =
            world.create_node(spatial_from_rect(ANIM_PREVIEW_HINT_RECT, false));
        let anim_preview_hint_run = world.create_text_run(Arc::from("Plays In -> Hold -> Out"));
        world.set_text(
            anim_preview_hint_node,
            TextInstance {
                run: anim_preview_hint_run,
                style: TextStyle {
                    font_size: 17.0,
                    color: TEXT_MUTED,
                    alignment: TextAlign::Left,
                },
                paint_key: PaintKey { order: 225, layer: 0 },
            },
        );

        // Updates tab nodes (hidden on other tabs, PaintKey orders 250..290).
        let update_card_node = world.create_node(spatial_from_rect(UPDATE_CARD_RECT, false));
        world.set_panel(
            update_card_node,
            solid_panel(SURFACE_PANEL, 12.0, 250, Some(BORDER_SUBTLE)),
        );
        let update_version_node = world.create_node(spatial_from_rect(UPDATE_VERSION_RECT, false));
        let update_version_run =
            world.create_text_run(Arc::from(concat!("Notipop-VR v", env!("CARGO_PKG_VERSION"))));
        world.set_text(
            update_version_node,
            TextInstance {
                run: update_version_run,
                style: TextStyle {
                    font_size: 24.0,
                    color: TEXT_PRIMARY,
                    alignment: TextAlign::Left,
                },
                paint_key: PaintKey { order: 251, layer: 0 },
            },
        );
        let update_repo_node = world.create_node(spatial_from_rect(UPDATE_REPO_RECT, false));
        let update_repo_run = world.create_text_run(Arc::from(GITHUB_REPO));
        world.set_text(
            update_repo_node,
            TextInstance {
                run: update_repo_run,
                style: TextStyle {
                    font_size: 16.0,
                    color: TEXT_MUTED,
                    alignment: TextAlign::Right,
                },
                paint_key: PaintKey { order: 252, layer: 0 },
            },
        );
        let update_dot_node = world.create_node(spatial_from_rect(UPDATE_DOT_RECT, false));
        let update_status_node = world.create_node(spatial_from_rect(UPDATE_STATUS_RECT, false));
        let update_status_run = world.create_text_run(Arc::from("Not checked yet"));

        let update_auto_label_node =
            world.create_node(spatial_from_rect(UPDATE_AUTO_LABEL_RECT, false));
        let update_auto_label_run = world.create_text_run(Arc::from("Auto-Update"));
        world.set_text(
            update_auto_label_node,
            TextInstance {
                run: update_auto_label_run,
                style: TextStyle {
                    font_size: 22.0,
                    color: TEXT_PRIMARY,
                    alignment: TextAlign::Left,
                },
                paint_key: PaintKey { order: 255, layer: 0 },
            },
        );
        let update_timing_label_node =
            world.create_node(spatial_from_rect(UPDATE_TIMING_LABEL_RECT, false));
        let update_timing_label_run = world.create_text_run(Arc::from("Install Timing"));
        world.set_text(
            update_timing_label_node,
            TextInstance {
                run: update_timing_label_run,
                style: TextStyle {
                    font_size: 22.0,
                    color: TEXT_PRIMARY,
                    alignment: TextAlign::Left,
                },
                paint_key: PaintKey { order: 256, layer: 0 },
            },
        );
        let update_timing_hint_node =
            world.create_node(spatial_from_rect(UPDATE_TIMING_HINT_RECT, false));
        let update_timing_hint_run = world.create_text_run(Arc::from("Restarts right away"));
        world.set_text(
            update_timing_hint_node,
            TextInstance {
                run: update_timing_hint_run,
                style: TextStyle {
                    font_size: 16.0,
                    color: TEXT_MUTED,
                    alignment: TextAlign::Left,
                },
                paint_key: PaintKey { order: 257, layer: 0 },
            },
        );
        let update_footnote_node =
            world.create_node(spatial_from_rect(UPDATE_FOOTNOTE_RECT, false));
        let update_footnote_run = world.create_text_run(Arc::from(
            "Hybrid Ed25519 + SLH-DSA (FIPS 205) + SHA-256 supply-chain verification",
        ));
        world.set_text(
            update_footnote_node,
            TextInstance {
                run: update_footnote_run,
                style: TextStyle {
                    font_size: 16.0,
                    color: TEXT_MUTED,
                    alignment: TextAlign::Left,
                },
                paint_key: PaintKey { order: 258, layer: 0 },
            },
        );
        let update_btn_nodes: [RenderNodeId; 6] = std::array::from_fn(|i| {
            world.create_node(spatial_from_rect(UPDATE_BUTTONS[i].rect, false))
        });
        let update_btn_text_nodes: [RenderNodeId; 6] = std::array::from_fn(|i| {
            let r = UPDATE_BUTTONS[i].rect;
            world.create_node(spatial_from_rect(
                PixelRect {
                    x: r.x + 8,
                    y: r.y + 4,
                    w: r.w - 16,
                    h: r.h - 14,
                },
                false,
            ))
        });
        let update_btn_runs: [TextRunHandle; 6] = std::array::from_fn(|i| {
            world.create_text_run(Arc::from(UPDATE_BUTTONS[i].label))
        });

        // Persistent footer buttons.
        let footer_btn_nodes: [RenderNodeId; 5] = std::array::from_fn(|i| {
            world.create_node(spatial_from_rect(FOOTER_BUTTONS[i].rect, true))
        });
        let footer_btn_runs: [TextRunHandle; 5] = std::array::from_fn(|i| {
            let r = FOOTER_BUTTONS[i].rect;
            let text_node = world.create_node(spatial_from_rect(
                PixelRect {
                    x: r.x + 8,
                    y: r.y + 4,
                    w: r.w - 16,
                    h: r.h - 14,
                },
                true,
            ));
            let run = world.create_text_run(Arc::from(FOOTER_BUTTONS[i].label));
            world.set_text(
                text_node,
                TextInstance {
                    run,
                    style: TextStyle {
                        font_size: 20.0,
                        color: TEXT_PRIMARY,
                        alignment: TextAlign::Center,
                    },
                    paint_key: PaintKey { order: 235 + i as u64, layer: 0 },
                },
            );
            run
        });

        world.sync_paint_index();

        Self {
            world,
            textures: TexturePixelMirror::new(),
            prepared_text: PreparedText::default(),
            view: ViewData {
                origin: [0.0, 0.0],
                size: [DASHBOARD_WIDTH as f32, DASHBOARD_HEIGHT as f32],
            },
            subtitle_run,
            status_dot_node,
            status_text_node,
            status_text_run,
            tab_nodes,
            slider_track_nodes,
            slider_fill_nodes,
            slider_thumb_nodes,
            slider_label_nodes,
            slider_value_nodes,
            slider_label_runs,
            slider_value_runs,
            sub_btn_nodes,
            sub_btn_text_nodes,
            sub_btn_runs,
            backend_label_node,
            backend_label_run,
            backend_btn_nodes,
            backend_btn_text_nodes,
            backend_btn_runs,
            anim_label_nodes,
            anim_btn_nodes,
            anim_btn_text_nodes,
            anim_preview_btn_node,
            anim_preview_btn_text_node,
            anim_preview_btn_run,
            anim_preview_hint_node,
            update_card_node,
            update_version_node,
            update_repo_node,
            update_dot_node,
            update_status_node,
            update_status_run,
            update_auto_label_node,
            update_timing_label_node,
            update_timing_hint_node,
            update_timing_hint_run,
            update_footnote_node,
            update_btn_nodes,
            update_btn_text_nodes,
            update_btn_runs,
            footer_btn_nodes,
            footer_btn_runs,
            cpu_words: vec![0u32; pixel_count],
            rgba_out: vec![0u8; pixel_count * 4],
            damage: Vec::with_capacity(24),
            scratch_val: String::with_capacity(64),
            prev: DashboardSnapshot::default(),
            premultiplied,
        }
    }

    pub fn render(
        &mut self,
        state: &DashboardState,
        active: &AppConfig,
        saved: &AppConfig,
        target_res: (u32, u32),
    ) -> &[u8] {
        let _ = self.render_inner(state, active, saved, target_res);
        &self.rgba_out
    }

    /// Return the previously rendered RGBA8 frame without re-running layout or rasterization.
    pub fn cached_rgba(&self) -> Option<&[u8]> {
        self.prev.valid.then_some(&self.rgba_out)
    }

    /// Render only if at least one control visually changed; returns `None` when no
    /// upload is needed (eliminating redundant OpenVR `SetOverlayRaw` calls).
    pub fn render_if_dirty(
        &mut self,
        state: &DashboardState,
        active: &AppConfig,
        saved: &AppConfig,
        target_res: (u32, u32),
    ) -> Option<&[u8]> {
        self.render_inner(state, active, saved, target_res)
            .then_some(&self.rgba_out)
    }

    fn render_inner(
        &mut self,
        state: &DashboardState,
        active: &AppConfig,
        saved: &AppConfig,
        target_res: (u32, u32),
    ) -> bool {
        let status = state.status(active, saved);
        let unapplied = !configs_match(&state.staged, active);
        let unsaved = !configs_match(&state.staged, saved) || !configs_match(active, saved);
        let hovered = state.hovered();
        let dragging = state.dragging();
        let auto_ppd = state.staged.overlay.auto_match_hmd_ppd;
        let dnd = state.staged.behavior.do_not_disturb;
        let privacy = state.staged.behavior.privacy_mode;
        let autostart = state.staged.behavior.autostart_with_steamvr;
        let face_viewer = state.staged.overlay.face_viewer;
        let listener_backend = state.staged.behavior.listener_backend;
        let active_backend_mode = active.behavior.listener_backend;
        let backend_status = state.backend_status;
        let entry_animation = state.staged.overlay.entry_animation;
        let exit_animation = state.staged.overlay.exit_animation;
        let queued_transition = state.staged.overlay.queued_transition;
        let anim_playing = state.animation_preview_playing;
        let updates_enabled = state.staged.updates.enabled;
        let update_timing = state.staged.updates.install_timing;
        let update_status_rev = state.update_status_rev;
        let sliders: &[SliderSpec] = match state.tab {
            DashboardTab::Placement => &PLACEMENT_SLIDERS,
            DashboardTab::Appearance => &APPEARANCE_SLIDERS,
            DashboardTab::Animation => &ANIMATION_SLIDERS,
            DashboardTab::Updates => &[],
        };
        let mut slider_vals = [0.0f32; MAX_SLIDER_ROWS];
        for (i, spec) in sliders.iter().enumerate() {
            slider_vals[i] = read_slider_value(&state.staged, spec.id);
        }

        let full_frame = !self.prev.valid || self.prev.tab != state.tab;
        self.damage.clear();

        // 0. Update subtitle live resolution readout (zero alloc & zero damage if unchanged).
        let subtitle_dirty =
            full_frame || self.prev.target_res != target_res || self.prev.auto_ppd != auto_ppd;
        if subtitle_dirty {
            self.scratch_val.clear();
            let mode_label = if auto_ppd { "Auto PPD" } else { "Manual" };
            let _ = write!(
                self.scratch_val,
                "Headset-relative · Render res: {}×{} px ({mode_label})",
                target_res.0, target_res.1
            );
            set_text_run_if_changed(&mut self.world, self.subtitle_run, &self.scratch_val);
            if !full_frame {
                self.damage.push(padded_damage(SUBTITLE_TEXT_RECT, 4));
            }
        }

        // 1. Update persistence status badge.
        if full_frame || self.prev.status != status {
            self.world.set_panel(
                self.status_dot_node,
                solid_panel(status.dot_color(), 7.0, 8, None),
            );
            set_text_run_if_changed(&mut self.world, self.status_text_run, status.label());
            self.world.set_text(
                self.status_text_node,
                TextInstance {
                    run: self.status_text_run,
                    style: TextStyle {
                        font_size: 18.0,
                        color: status.text_color(),
                        alignment: TextAlign::Left,
                    },
                    paint_key: PaintKey { order: 9, layer: 0 },
                },
            );
            if !full_frame {
                self.damage.push(padded_damage(STATUS_BADGE_RECT, 4));
            }
        }

        // 2. Update tabs.
        let tab_specs = [
            (TAB_PLACEMENT_BTN, state.tab == DashboardTab::Placement),
            (TAB_APPEARANCE_BTN, state.tab == DashboardTab::Appearance),
            (TAB_ANIMATION_BTN, state.tab == DashboardTab::Animation),
            (TAB_UPDATES_BTN, state.tab == DashboardTab::Updates),
        ];
        for (i, (spec, is_selected)) in tab_specs.iter().enumerate() {
            let now_hov = hovered == Some(spec.id);
            let prev_hov = self.prev.hovered == Some(spec.id);
            if full_frame || now_hov != prev_hov {
                let order = 20 + (i as u64) * 4;
                let panel = if *is_selected {
                    gradient_panel(
                        if now_hov { ACCENT_HOVER_TOP } else { ACCENT_TOP },
                        if now_hov { ACCENT_HOVER_BOTTOM } else { ACCENT_BOTTOM },
                        10.0,
                        order,
                        Some(BORDER_ACTIVE),
                    )
                } else {
                    solid_panel(
                        if now_hov { SURFACE_HOVER } else { SURFACE_PANEL },
                        10.0,
                        order,
                        Some(BORDER_SUBTLE),
                    )
                };
                self.world.set_panel(self.tab_nodes[i], panel);
                if !full_frame {
                    self.damage.push(padded_damage(spec.rect, 4));
                }
            }
        }

        // 3. Update active tab slider rows (only rows whose value or hover/drag changed!).
        for (row, &val) in slider_vals.iter().enumerate() {
            if let Some(spec) = sliders.get(row) {
                let active_row = hovered == Some(spec.id) || dragging == Some(spec.id);
                let prev_active_row =
                    self.prev.hovered == Some(spec.id) || self.prev.dragging == Some(spec.id);
                let row_dirty = full_frame
                    || active_row != prev_active_row
                    || val.to_bits() != self.prev.slider_vals[row].to_bits();
                if !row_dirty {
                    continue;
                }

                let t = ((val - spec.min) / (spec.max - spec.min)).clamp(0.0, 1.0);
                let row_u = row as u64;

                if full_frame {
                    self.world.update_node(
                        self.slider_track_nodes[row],
                        spatial_from_rect(spec.track_rect, true),
                    );
                    self.world.set_panel(
                        self.slider_track_nodes[row],
                        solid_panel(TRACK_BG, 6.0, 40 + row_u, Some(BORDER_SUBTLE)),
                    );
                    self.world.update_node(
                        self.slider_label_nodes[row],
                        spatial_from_rect(spec.label_rect, true),
                    );
                    set_text_run_if_changed(
                        &mut self.world,
                        self.slider_label_runs[row],
                        spec.label,
                    );
                    self.world.update_node(
                        self.slider_value_nodes[row],
                        spatial_from_rect(spec.value_rect, true),
                    );
                }

                let fill_w = ((spec.track_rect.w as f32) * t).round().max(12.0) as u32;
                let fill_rect = PixelRect {
                    x: spec.track_rect.x,
                    y: spec.track_rect.y,
                    w: fill_w.min(spec.track_rect.w),
                    h: spec.track_rect.h,
                };
                self.world
                    .update_node(self.slider_fill_nodes[row], spatial_from_rect(fill_rect, true));
                self.world.set_panel(
                    self.slider_fill_nodes[row],
                    gradient_panel(
                        if active_row { ACCENT_HOVER_TOP } else { ACCENT_TOP },
                        if active_row { ACCENT_HOVER_BOTTOM } else { ACCENT_BOTTOM },
                        6.0,
                        60 + row_u,
                        None,
                    ),
                );

                let thumb_size: u32 = if active_row { 28 } else { 24 };
                let thumb_cx = spec.track_rect.x + ((spec.track_rect.w as f32) * t).round() as u32;
                let thumb_rect = PixelRect {
                    x: thumb_cx.saturating_sub(thumb_size / 2),
                    y: spec.track_rect.y + spec.track_rect.h / 2 - thumb_size / 2,
                    w: thumb_size,
                    h: thumb_size,
                };
                self.world
                    .update_node(self.slider_thumb_nodes[row], spatial_from_rect(thumb_rect, true));
                self.world.set_panel(
                    self.slider_thumb_nodes[row],
                    solid_panel(
                        THUMB_COLOR,
                        thumb_size as f32 * 0.5,
                        80 + row_u,
                        Some(if active_row { BORDER_ACTIVE } else { BORDER_SUBTLE }),
                    ),
                );

                format_slider_value_into(spec.id, val, &mut self.scratch_val);
                set_text_run_if_changed(
                    &mut self.world,
                    self.slider_value_runs[row],
                    &self.scratch_val,
                );

                if !full_frame {
                    // Single compact band covering track + thumb overhang + value readout (~4.8% of frame).
                    let row_top = spec.hit_rect.y.saturating_sub(4);
                    let row_right = (spec.value_rect.x + spec.value_rect.w + 8).min(DASHBOARD_WIDTH - CARD_PAD);
                    let row_left = spec.track_rect.x.saturating_sub(18);
                    self.damage.push(DamageRect::new(
                        row_left as i32,
                        row_top as i32,
                        row_right.saturating_sub(row_left),
                        spec.hit_rect.h + 8,
                    ));
                }
            } else if full_frame {
                self.world.update_node(
                    self.slider_track_nodes[row],
                    spatial_from_rect(PixelRect { x: 0, y: 0, w: 10, h: 10 }, false),
                );
                self.world.update_node(
                    self.slider_fill_nodes[row],
                    spatial_from_rect(PixelRect { x: 0, y: 0, w: 10, h: 10 }, false),
                );
                self.world.update_node(
                    self.slider_thumb_nodes[row],
                    spatial_from_rect(PixelRect { x: 0, y: 0, w: 10, h: 10 }, false),
                );
                self.world.update_node(
                    self.slider_label_nodes[row],
                    spatial_from_rect(PixelRect { x: 0, y: 0, w: 10, h: 10 }, false),
                );
                self.world.update_node(
                    self.slider_value_nodes[row],
                    spatial_from_rect(PixelRect { x: 0, y: 0, w: 10, h: 10 }, false),
                );
            }
        }

        // 4. Update tab sub-buttons (anchor presets or toggles).
        let sub_buttons: &[ButtonSpec] = match state.tab {
            DashboardTab::Placement => &PLACEMENT_PRESETS,
            DashboardTab::Appearance => &APPEARANCE_TOGGLES,
            DashboardTab::Animation | DashboardTab::Updates => &[],
        };
        for i in 0..MAX_SUB_BUTTONS {
            if let Some(spec) = sub_buttons.get(i) {
                let now_hov = hovered == Some(spec.id);
                let prev_hov = self.prev.hovered == Some(spec.id);
                let highlighted = match spec.id {
                    ControlId::ToggleAutoPpd => auto_ppd,
                    ControlId::ToggleDnd => dnd,
                    ControlId::TogglePrivacy => privacy != PrivacyMode::Off,
                    ControlId::ToggleAutostart => autostart,
                    ControlId::ToggleFaceViewer => face_viewer,
                    _ => false,
                };
                let state_changed = match spec.id {
                    ControlId::ToggleAutoPpd => auto_ppd != self.prev.auto_ppd,
                    ControlId::ToggleDnd => dnd != self.prev.dnd,
                    ControlId::TogglePrivacy => privacy != self.prev.privacy,
                    ControlId::ToggleAutostart => autostart != self.prev.autostart,
                    ControlId::ToggleFaceViewer => face_viewer != self.prev.face_viewer,
                    _ => false,
                };
                if !full_frame && now_hov == prev_hov && !state_changed {
                    continue;
                }
                self.world
                    .update_node(self.sub_btn_nodes[i], spatial_from_rect(spec.rect, true));
                self.world.set_panel(
                    self.sub_btn_nodes[i],
                    if highlighted {
                        gradient_panel(
                            if now_hov { ACCENT_HOVER_TOP } else { ACCENT_TOP },
                            if now_hov { ACCENT_HOVER_BOTTOM } else { ACCENT_BOTTOM },
                            10.0,
                            160 + i as u64,
                            Some(BORDER_ACTIVE),
                        )
                    } else {
                        solid_panel(
                            if now_hov { SURFACE_HOVER } else { SURFACE_PANEL },
                            10.0,
                            160 + i as u64,
                            Some(if now_hov { BORDER_ACTIVE } else { BORDER_SUBTLE }),
                        )
                    },
                );

                let text_rect = PixelRect {
                    x: spec.rect.x + 8,
                    y: spec.rect.y + 4,
                    w: spec.rect.w - 16,
                    h: spec.rect.h - 14,
                };
                self.world
                    .update_node(self.sub_btn_text_nodes[i], spatial_from_rect(text_rect, true));
                let label = dynamic_button_label(spec, state);
                set_text_run_if_changed(&mut self.world, self.sub_btn_runs[i], label);
                if !full_frame {
                    self.damage.push(padded_damage(spec.rect, 4));
                }
            } else if full_frame {
                self.world.update_node(
                    self.sub_btn_nodes[i],
                    spatial_from_rect(PixelRect { x: 0, y: 0, w: 10, h: 10 }, false),
                );
                self.world.update_node(
                    self.sub_btn_text_nodes[i],
                    spatial_from_rect(PixelRect { x: 0, y: 0, w: 10, h: 10 }, false),
                );
            }
        }

        // 4b. Update Appearance listener backend selector row (synced live with OS fallback state).
        match state.tab {
            DashboardTab::Appearance => {
                let is_fallback = backend_status.is_fallback_for(active_backend_mode);
                let prev_is_fallback =
                    self.prev.backend_status.is_fallback_for(self.prev.active_backend_mode);
                let label_dirty = full_frame
                    || self.prev.backend_status.active != backend_status.active
                    || prev_is_fallback != is_fallback;
                if label_dirty {
                    self.world.update_node(
                        self.backend_label_node,
                        spatial_from_rect(BACKEND_LABEL_RECT, true),
                    );
                    self.scratch_val.clear();
                    let label_color = match backend_status.active {
                        Some(running) if is_fallback => {
                            let _ = write!(
                                self.scratch_val,
                                "Listener (Fallback: {})",
                                running.short_label()
                            );
                            TEXT_UNAPPLIED
                        }
                        Some(running) => {
                            let _ = write!(
                                self.scratch_val,
                                "Listener (Active: {})",
                                running.short_label()
                            );
                            TEXT_PRIMARY
                        }
                        None => {
                            self.scratch_val.push_str("Listener (Unavailable)");
                            TEXT_ERROR
                        }
                    };
                    set_text_run_if_changed(
                        &mut self.world,
                        self.backend_label_run,
                        &self.scratch_val,
                    );
                    self.world.set_text(
                        self.backend_label_node,
                        TextInstance {
                            run: self.backend_label_run,
                            style: TextStyle {
                                font_size: 20.0,
                                color: label_color,
                                alignment: TextAlign::Left,
                            },
                            paint_key: PaintKey { order: 188, layer: 0 },
                        },
                    );
                    if !full_frame {
                        self.damage.push(padded_damage(BACKEND_LABEL_RECT, 4));
                    }
                }

                for (i, spec) in BACKEND_BUTTONS.iter().enumerate() {
                    let btn_mode = match spec.id {
                        ControlId::BackendAuto => ListenerBackendMode::Auto,
                        ControlId::BackendWinRt => ListenerBackendMode::WinRt,
                        ControlId::BackendWpnDb => ListenerBackendMode::WpnDb,
                        _ => unreachable!(),
                    };
                    let enabled = state.is_control_enabled(spec.id);
                    let prev_enabled = match spec.id {
                        ControlId::BackendAuto => {
                            self.prev.backend_status.winrt_available
                                || self.prev.backend_status.wpndb_available
                        }
                        ControlId::BackendWinRt => self.prev.backend_status.winrt_available,
                        ControlId::BackendWpnDb => self.prev.backend_status.wpndb_available,
                        _ => true,
                    };
                    let selected = enabled && listener_backend == btn_mode;
                    let prev_selected = prev_enabled && self.prev.listener_backend == btn_mode;
                    let now_hov = enabled && hovered == Some(spec.id);
                    let prev_hov = prev_enabled && self.prev.hovered == Some(spec.id);

                    if !full_frame
                        && enabled == prev_enabled
                        && selected == prev_selected
                        && now_hov == prev_hov
                    {
                        continue;
                    }

                    self.world
                        .update_node(self.backend_btn_nodes[i], spatial_from_rect(spec.rect, true));
                    let panel = if !enabled {
                        solid_panel(
                            SURFACE_DISABLED,
                            10.0,
                            190 + i as u64,
                            Some(BORDER_DISABLED),
                        )
                    } else if selected {
                        gradient_panel(
                            if now_hov { ACCENT_HOVER_TOP } else { ACCENT_TOP },
                            if now_hov { ACCENT_HOVER_BOTTOM } else { ACCENT_BOTTOM },
                            10.0,
                            190 + i as u64,
                            Some(BORDER_ACTIVE),
                        )
                    } else {
                        solid_panel(
                            if now_hov { SURFACE_HOVER } else { SURFACE_PANEL },
                            10.0,
                            190 + i as u64,
                            Some(if now_hov { BORDER_ACTIVE } else { BORDER_SUBTLE }),
                        )
                    };
                    self.world.set_panel(self.backend_btn_nodes[i], panel);

                    let text_rect = PixelRect {
                        x: spec.rect.x + 8,
                        y: spec.rect.y + 4,
                        w: spec.rect.w - 16,
                        h: spec.rect.h - 14,
                    };
                    self.world.update_node(
                        self.backend_btn_text_nodes[i],
                        spatial_from_rect(text_rect, true),
                    );
                    self.world.set_text(
                        self.backend_btn_text_nodes[i],
                        TextInstance {
                            run: self.backend_btn_runs[i],
                            style: TextStyle {
                                font_size: 19.0,
                                color: if enabled { TEXT_PRIMARY } else { TEXT_DISABLED },
                                alignment: TextAlign::Center,
                            },
                            paint_key: PaintKey {
                                order: 195 + i as u64,
                                layer: 0,
                            },
                        },
                    );
                    if !full_frame {
                        self.damage.push(padded_damage(spec.rect, 4));
                    }
                }
            }
            DashboardTab::Placement | DashboardTab::Animation | DashboardTab::Updates if full_frame => {
                self.world.update_node(
                    self.backend_label_node,
                    spatial_from_rect(PixelRect { x: 0, y: 0, w: 10, h: 10 }, false),
                );
                for i in 0..3 {
                    self.world.update_node(
                        self.backend_btn_nodes[i],
                        spatial_from_rect(PixelRect { x: 0, y: 0, w: 10, h: 10 }, false),
                    );
                    self.world.update_node(
                        self.backend_btn_text_nodes[i],
                        spatial_from_rect(PixelRect { x: 0, y: 0, w: 10, h: 10 }, false),
                    );
                }
            }
            DashboardTab::Placement | DashboardTab::Animation | DashboardTab::Updates => {}
        }

        // 4c. Update Animation tab style selectors & full-animation preview button.
        match state.tab {
            DashboardTab::Animation => {
                if full_frame {
                    for (i, &(_, rect)) in ANIM_STYLE_LABELS.iter().enumerate() {
                        self.world
                            .update_node(self.anim_label_nodes[i], spatial_from_rect(rect, true));
                    }
                    self.world.update_node(
                        self.anim_preview_hint_node,
                        spatial_from_rect(ANIM_PREVIEW_HINT_RECT, true),
                    );
                }
                for (i, spec) in ANIM_STYLE_BUTTONS.iter().enumerate() {
                    let (selected, prev_selected) = match spec.id {
                        ControlId::AnimEntryFade => (
                            entry_animation == TransitionStyle::Fade,
                            self.prev.entry_animation == TransitionStyle::Fade,
                        ),
                        ControlId::AnimEntryPop => (
                            entry_animation == TransitionStyle::Pop,
                            self.prev.entry_animation == TransitionStyle::Pop,
                        ),
                        ControlId::AnimExitFade => (
                            exit_animation == TransitionStyle::Fade,
                            self.prev.exit_animation == TransitionStyle::Fade,
                        ),
                        ControlId::AnimExitPop => (
                            exit_animation == TransitionStyle::Pop,
                            self.prev.exit_animation == TransitionStyle::Pop,
                        ),
                        ControlId::AnimQueuedFade => (
                            queued_transition == TransitionStyle::Fade,
                            self.prev.queued_transition == TransitionStyle::Fade,
                        ),
                        ControlId::AnimQueuedPop => (
                            queued_transition == TransitionStyle::Pop,
                            self.prev.queued_transition == TransitionStyle::Pop,
                        ),
                        _ => unreachable!(),
                    };
                    let now_hov = hovered == Some(spec.id);
                    let prev_hov = self.prev.hovered == Some(spec.id);
                    if !full_frame && selected == prev_selected && now_hov == prev_hov {
                        continue;
                    }
                    self.world
                        .update_node(self.anim_btn_nodes[i], spatial_from_rect(spec.rect, true));
                    self.world.set_panel(
                        self.anim_btn_nodes[i],
                        if selected {
                            gradient_panel(
                                if now_hov { ACCENT_HOVER_TOP } else { ACCENT_TOP },
                                if now_hov { ACCENT_HOVER_BOTTOM } else { ACCENT_BOTTOM },
                                10.0,
                                208 + i as u64,
                                Some(BORDER_ACTIVE),
                            )
                        } else {
                            solid_panel(
                                if now_hov { SURFACE_HOVER } else { SURFACE_PANEL },
                                10.0,
                                208 + i as u64,
                                Some(if now_hov { BORDER_ACTIVE } else { BORDER_SUBTLE }),
                            )
                        },
                    );
                    let text_rect = PixelRect {
                        x: spec.rect.x + 8,
                        y: spec.rect.y + 4,
                        w: spec.rect.w - 16,
                        h: spec.rect.h - 14,
                    };
                    self.world
                        .update_node(self.anim_btn_text_nodes[i], spatial_from_rect(text_rect, true));
                    if !full_frame {
                        self.damage.push(padded_damage(spec.rect, 4));
                    }
                }

                let play_hov = hovered == Some(ControlId::AnimPreviewPlay);
                let prev_play_hov = self.prev.hovered == Some(ControlId::AnimPreviewPlay);
                if full_frame
                    || play_hov != prev_play_hov
                    || anim_playing != self.prev.animation_preview_playing
                {
                    self.world.update_node(
                        self.anim_preview_btn_node,
                        spatial_from_rect(ANIM_PREVIEW_BTN.rect, true),
                    );
                    self.world.set_panel(
                        self.anim_preview_btn_node,
                        if anim_playing {
                            gradient_panel(
                                if play_hov { SAVE_HOVER_TOP } else { SAVE_TOP },
                                if play_hov { SAVE_HOVER_BOTTOM } else { SAVE_BOTTOM },
                                10.0,
                                223,
                                Some([0.28, 0.90, 0.56, 0.90]),
                            )
                        } else {
                            gradient_panel(
                                if play_hov { ACCENT_HOVER_TOP } else { ACCENT_TOP },
                                if play_hov { ACCENT_HOVER_BOTTOM } else { ACCENT_BOTTOM },
                                10.0,
                                223,
                                Some(BORDER_ACTIVE),
                            )
                        },
                    );
                    self.world.update_node(
                        self.anim_preview_btn_text_node,
                        spatial_from_rect(
                            PixelRect {
                                x: ANIM_PREVIEW_BTN.rect.x + 8,
                                y: ANIM_PREVIEW_BTN.rect.y + 4,
                                w: ANIM_PREVIEW_BTN.rect.w - 16,
                                h: ANIM_PREVIEW_BTN.rect.h - 14,
                            },
                            true,
                        ),
                    );
                    set_text_run_if_changed(
                        &mut self.world,
                        self.anim_preview_btn_run,
                        if anim_playing {
                            "Stop Preview"
                        } else {
                            "Play Full Preview"
                        },
                    );
                    if !full_frame {
                        self.damage.push(padded_damage(ANIM_PREVIEW_BTN.rect, 4));
                    }
                }
            }
            DashboardTab::Placement | DashboardTab::Appearance | DashboardTab::Updates if full_frame => {
                let hidden = spatial_from_rect(PixelRect { x: 0, y: 0, w: 10, h: 10 }, false);
                for &n in &self.anim_label_nodes {
                    self.world.update_node(n, hidden);
                }
                for i in 0..6 {
                    self.world.update_node(self.anim_btn_nodes[i], hidden);
                    self.world.update_node(self.anim_btn_text_nodes[i], hidden);
                }
                self.world.update_node(self.anim_preview_btn_node, hidden);
                self.world.update_node(self.anim_preview_btn_text_node, hidden);
                self.world.update_node(self.anim_preview_hint_node, hidden);
            }
            DashboardTab::Placement | DashboardTab::Appearance | DashboardTab::Updates => {}
        }

        // 4d. Update GitHub Auto-Updater tab.
        match state.tab {
            DashboardTab::Updates => {
                if full_frame {
                    self.world
                        .update_node(self.update_card_node, spatial_from_rect(UPDATE_CARD_RECT, true));
                    self.world.update_node(
                        self.update_version_node,
                        spatial_from_rect(UPDATE_VERSION_RECT, true),
                    );
                    self.world
                        .update_node(self.update_repo_node, spatial_from_rect(UPDATE_REPO_RECT, true));
                    self.world
                        .update_node(self.update_dot_node, spatial_from_rect(UPDATE_DOT_RECT, true));
                    self.world.update_node(
                        self.update_status_node,
                        spatial_from_rect(UPDATE_STATUS_RECT, true),
                    );
                    self.world.update_node(
                        self.update_auto_label_node,
                        spatial_from_rect(UPDATE_AUTO_LABEL_RECT, true),
                    );
                    self.world.update_node(
                        self.update_timing_label_node,
                        spatial_from_rect(UPDATE_TIMING_LABEL_RECT, true),
                    );
                    self.world.update_node(
                        self.update_timing_hint_node,
                        spatial_from_rect(UPDATE_TIMING_HINT_RECT, true),
                    );
                    self.world.update_node(
                        self.update_footnote_node,
                        spatial_from_rect(UPDATE_FOOTNOTE_RECT, true),
                    );
                }
                if full_frame || self.prev.update_status_rev != update_status_rev {
                    let (dot_col, txt_col) = update_status_colors(&state.update_status);
                    self.world
                        .set_panel(self.update_dot_node, solid_panel(dot_col, 6.0, 253, None));
                    state.update_status.write_short_label(&mut self.scratch_val);
                    set_text_run_if_changed(
                        &mut self.world,
                        self.update_status_run,
                        &self.scratch_val,
                    );
                    self.world.set_text(
                        self.update_status_node,
                        TextInstance {
                            run: self.update_status_run,
                            style: TextStyle {
                                font_size: 19.0,
                                color: txt_col,
                                alignment: TextAlign::Left,
                            },
                            paint_key: PaintKey { order: 254, layer: 0 },
                        },
                    );
                    if !full_frame {
                        self.damage.push(padded_damage(UPDATE_CARD_RECT, 4));
                    }
                }
                if full_frame || self.prev.update_timing != update_timing || self.prev.updates_enabled != updates_enabled {
                    let hint = if !updates_enabled {
                        "Auto-check off"
                    } else if update_timing == UpdateInstallTiming::SameStartup {
                        "Restarts right away"
                    } else {
                        "Applies next launch"
                    };
                    set_text_run_if_changed(&mut self.world, self.update_timing_hint_run, hint);
                    if !full_frame {
                        self.damage.push(padded_damage(UPDATE_TIMING_HINT_RECT, 4));
                    }
                }
                for (i, spec) in UPDATE_BUTTONS.iter().enumerate() {
                    let enabled = state.is_control_enabled(spec.id);
                    let selected = match spec.id {
                        ControlId::UpdateAutoOn => updates_enabled,
                        ControlId::UpdateAutoOff => !updates_enabled,
                        ControlId::UpdateSameStartup => {
                            enabled && update_timing == UpdateInstallTiming::SameStartup
                        }
                        ControlId::UpdateNextStartup => {
                            enabled && update_timing == UpdateInstallTiming::NextStartup
                        }
                        _ => false,
                    };
                    let install_ready =
                        spec.id == ControlId::UpdateInstallNow && enabled;
                    let now_hov = enabled && hovered == Some(spec.id);
                    let dirty_btn = full_frame
                        || self.prev.updates_enabled != updates_enabled
                        || self.prev.update_timing != update_timing
                        || self.prev.update_status_rev != update_status_rev
                        || (hovered == Some(spec.id)) != (self.prev.hovered == Some(spec.id));
                    if !dirty_btn {
                        continue;
                    }
                    self.world
                        .update_node(self.update_btn_nodes[i], spatial_from_rect(spec.rect, true));
                    let panel = if !enabled {
                        solid_panel(
                            SURFACE_DISABLED,
                            10.0,
                            260 + i as u64,
                            Some(BORDER_DISABLED),
                        )
                    } else if install_ready {
                        gradient_panel(
                            if now_hov { SAVE_HOVER_TOP } else { SAVE_TOP },
                            if now_hov { SAVE_HOVER_BOTTOM } else { SAVE_BOTTOM },
                            10.0,
                            260 + i as u64,
                            Some([0.28, 0.90, 0.56, 0.90]),
                        )
                    } else if selected {
                        gradient_panel(
                            if now_hov { ACCENT_HOVER_TOP } else { ACCENT_TOP },
                            if now_hov { ACCENT_HOVER_BOTTOM } else { ACCENT_BOTTOM },
                            10.0,
                            260 + i as u64,
                            Some(BORDER_ACTIVE),
                        )
                    } else {
                        solid_panel(
                            if now_hov { SURFACE_HOVER } else { SURFACE_PANEL },
                            10.0,
                            260 + i as u64,
                            Some(if now_hov { BORDER_ACTIVE } else { BORDER_SUBTLE }),
                        )
                    };
                    self.world.set_panel(self.update_btn_nodes[i], panel);
                    let text_rect = PixelRect {
                        x: spec.rect.x + 8,
                        y: spec.rect.y + 4,
                        w: spec.rect.w - 16,
                        h: spec.rect.h - 14,
                    };
                    self.world.update_node(
                        self.update_btn_text_nodes[i],
                        spatial_from_rect(text_rect, true),
                    );
                    self.world.set_text(
                        self.update_btn_text_nodes[i],
                        TextInstance {
                            run: self.update_btn_runs[i],
                            style: TextStyle {
                                font_size: 19.0,
                                color: if enabled { TEXT_PRIMARY } else { TEXT_DISABLED },
                                alignment: TextAlign::Center,
                            },
                            paint_key: PaintKey {
                                order: 270 + i as u64,
                                layer: 0,
                            },
                        },
                    );
                    if !full_frame {
                        self.damage.push(padded_damage(spec.rect, 4));
                    }
                }
            }
            _ if full_frame => {
                let hidden = spatial_from_rect(PixelRect { x: 0, y: 0, w: 10, h: 10 }, false);
                for n in [
                    self.update_card_node,
                    self.update_version_node,
                    self.update_repo_node,
                    self.update_dot_node,
                    self.update_status_node,
                    self.update_auto_label_node,
                    self.update_timing_label_node,
                    self.update_timing_hint_node,
                    self.update_footnote_node,
                ] {
                    self.world.update_node(n, hidden);
                }
                for i in 0..6 {
                    self.world.update_node(self.update_btn_nodes[i], hidden);
                    self.world.update_node(self.update_btn_text_nodes[i], hidden);
                }
            }
            _ => {}
        }

        // 5. Update persistent footer buttons.
        for (i, spec) in FOOTER_BUTTONS.iter().enumerate() {
            let now_hov = hovered == Some(spec.id);
            let prev_hov = self.prev.hovered == Some(spec.id);
            let btn_state_changed = match spec.id {
                ControlId::FooterPreview => state.preview_enabled != self.prev.preview_enabled,
                ControlId::FooterApply => unapplied != self.prev.unapplied,
                ControlId::FooterSave => {
                    unsaved != self.prev.unsaved || state.last_save_error != self.prev.save_error
                }
                _ => false,
            };
            if !full_frame && now_hov == prev_hov && !btn_state_changed {
                continue;
            }
            let order = 228 + i as u64;
            let panel = match spec.id {
                ControlId::FooterPreview if state.preview_enabled => gradient_panel(
                    if now_hov { ACCENT_HOVER_TOP } else { ACCENT_TOP },
                    if now_hov { ACCENT_HOVER_BOTTOM } else { ACCENT_BOTTOM },
                    10.0,
                    order,
                    Some(BORDER_ACTIVE),
                ),
                ControlId::FooterApply if unapplied => gradient_panel(
                    if now_hov { ACCENT_HOVER_TOP } else { ACCENT_TOP },
                    if now_hov { ACCENT_HOVER_BOTTOM } else { ACCENT_BOTTOM },
                    10.0,
                    order,
                    Some(BORDER_ACTIVE),
                ),
                ControlId::FooterSave if unsaved || state.last_save_error => gradient_panel(
                    if now_hov { SAVE_HOVER_TOP } else { SAVE_TOP },
                    if now_hov { SAVE_HOVER_BOTTOM } else { SAVE_BOTTOM },
                    10.0,
                    order,
                    Some([0.28, 0.90, 0.56, 0.90]),
                ),
                _ => solid_panel(
                    if now_hov { SURFACE_HOVER } else { SURFACE_PANEL },
                    10.0,
                    order,
                    Some(if now_hov { BORDER_ACTIVE } else { BORDER_SUBTLE }),
                ),
            };
            self.world.set_panel(self.footer_btn_nodes[i], panel);

            if full_frame || btn_state_changed {
                let label = if spec.id == ControlId::FooterPreview {
                    if state.preview_enabled {
                        "Preview: ON"
                    } else {
                        "Preview: OFF"
                    }
                } else {
                    spec.label
                };
                set_text_run_if_changed(&mut self.world, self.footer_btn_runs[i], label);
            }
            if !full_frame {
                self.damage.push(padded_damage(spec.rect, 4));
            }
        }

        // Fast no-op exit if nothing visually changed since last render.
        if !full_frame && self.damage.is_empty() {
            return false;
        }

        if full_frame {
            self.world.sync_paint_index();
        }

        let mut target = nexa_render_cpu::FrameTarget {
            buffer: &mut self.cpu_words,
            width: DASHBOARD_WIDTH,
            height: DASHBOARD_HEIGHT,
        };
        let damage_slice: &[DamageRect] = if full_frame { &[] } else { &self.damage };
        render_frame_with_background(
            &self.world,
            &self.textures,
            &mut target,
            &self.view,
            damage_slice,
            RenderOutputId::PRIMARY,
            &mut self.prepared_text,
            None,
        );

        if full_frame {
            swizzle_dashboard_rounded_rgba8(&self.cpu_words, &mut self.rgba_out, self.premultiplied);
        } else {
            swizzle_dashboard_damage_rects(
                &self.cpu_words,
                &mut self.rgba_out,
                &self.damage,
                self.premultiplied,
            );
        }

        self.prev = DashboardSnapshot {
            valid: true,
            tab: state.tab,
            hovered,
            dragging,
            status,
            target_res,
            auto_ppd,
            dnd,
            privacy,
            autostart,
            face_viewer,
            listener_backend,
            active_backend_mode,
            backend_status,
            entry_animation,
            exit_animation,
            queued_transition,
            animation_preview_playing: anim_playing,
            updates_enabled,
            update_timing,
            update_status_rev,
            preview_enabled: state.preview_enabled,
            unapplied,
            unsaved,
            save_error: state.last_save_error,
            slider_vals,
        };
        true
    }

    pub fn save_preview_png(&self, path: &Path) -> Result<(), String> {
        image::save_buffer(
            path,
            &self.rgba_out,
            DASHBOARD_WIDTH,
            DASHBOARD_HEIGHT,
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|e| e.to_string())
    }
}

fn dynamic_button_label<'a>(spec: &'a ButtonSpec, state: &DashboardState) -> &'a str {
    match spec.id {
        ControlId::ToggleAutoPpd => {
            if state.staged.overlay.auto_match_hmd_ppd {
                "Auto PPD: ON"
            } else {
                "Auto PPD: OFF"
            }
        }
        ControlId::ToggleDnd => {
            if state.staged.behavior.do_not_disturb {
                "DND: ON"
            } else {
                "DND: OFF"
            }
        }
        ControlId::TogglePrivacy => match state.staged.behavior.privacy_mode {
            PrivacyMode::Off => "Privacy: Off",
            PrivacyMode::HideBody => "Privacy: Body",
            PrivacyMode::HideTitleAndBody => "Privacy: All",
        },
        ControlId::ToggleAutostart => {
            if state.staged.behavior.autostart_with_steamvr {
                "Autostart: ON"
            } else {
                "Autostart: OFF"
            }
        }
        ControlId::ToggleFaceViewer => {
            if state.staged.overlay.face_viewer {
                "Face Eyes: ON"
            } else {
                "Face Eyes: OFF"
            }
        }
        _ => spec.label,
    }
}

fn create_button_node(world: &mut RenderWorld, spec: ButtonSpec, order: u64) -> RenderNodeId {
    let btn_node = world.create_node(spatial_from_rect(spec.rect, true));
    let text_node = world.create_node(spatial_from_rect(
        PixelRect {
            x: spec.rect.x + 8,
            y: spec.rect.y + 3,
            w: spec.rect.w - 16,
            h: spec.rect.h - 12,
        },
        true,
    ));
    let run = world.create_text_run(Arc::from(spec.label));
    world.set_text(
        text_node,
        TextInstance {
            run,
            style: TextStyle {
                font_size: 20.0,
                color: TEXT_PRIMARY,
                alignment: TextAlign::Center,
            },
            paint_key: PaintKey {
                order: order + 1,
                layer: 0,
            },
        },
    );
    btn_node
}

fn solid_panel(color: [f32; 4], radius: f32, order: u64, border: Option<[f32; 4]>) -> PanelInstance {
    gradient_panel(color, color, radius, order, border)
}

fn gradient_panel(
    top_color: [f32; 4],
    bottom_color: [f32; 4],
    radius: f32,
    order: u64,
    border: Option<[f32; 4]>,
) -> PanelInstance {
    PanelInstance {
        style: PanelStyle {
            radius,
            top_color,
            bottom_color,
            state: VisualState::Unfocused,
            border_top_sides: border,
            border_bottom: border,
        },
        paint_key: PaintKey { order, layer: 0 },
    }
}

fn spatial_from_rect(rect: PixelRect, visible: bool) -> SpatialRecord {
    SpatialRecord {
        x: rect.x as f32,
        y: rect.y as f32,
        w: rect.w,
        h: rect.h,
        bounds: Bounds {
            min_x: rect.x as f32,
            min_y: rect.y as f32,
            max_x: (rect.x + rect.w) as f32,
            max_y: (rect.y + rect.h) as f32,
        },
        visible,
        spawn_order: 0,
        output: OutputSelector::All,
    }
}

fn set_text_run_if_changed(world: &mut RenderWorld, run: TextRunHandle, next: &str) {
    if world.text_run_content_ref(run).map(|s| s.as_ref()) != Some(next) {
        world.set_text_run(run, Arc::from(next));
    }
}

fn next_update_status_rev() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_UPDATE_STATUS_REV: AtomicU64 = AtomicU64::new(1);
    NEXT_UPDATE_STATUS_REV.fetch_add(1, Ordering::Relaxed)
}

const fn update_status_colors(status: &UpdateStatus) -> ([f32; 4], [u8; 4]) {
    match status {
        UpdateStatus::UpToDate { .. } => (STATUS_SAVED_DOT, TEXT_SAVED),
        UpdateStatus::Checking
        | UpdateStatus::Downloading { .. }
        | UpdateStatus::Installing { .. } => (STATUS_APPLIED_DOT, TEXT_APPLIED),
        UpdateStatus::Available { .. }
        | UpdateStatus::ReadyNextStartup { .. }
        | UpdateStatus::ReadyToInstall { .. } => (STATUS_UNAPPLIED_DOT, TEXT_UNAPPLIED),
        UpdateStatus::Error { .. } => (STATUS_ERROR_DOT, TEXT_ERROR),
        UpdateStatus::Idle | UpdateStatus::Disabled => (BORDER_SUBTLE, TEXT_MUTED),
    }
}

#[inline]
fn padded_damage(r: PixelRect, pad: u32) -> DamageRect {
    let x = r.x.saturating_sub(pad);
    let y = r.y.saturating_sub(pad);
    let right = r.x.saturating_add(r.w).saturating_add(pad).min(DASHBOARD_WIDTH - CARD_PAD);
    let bottom = r.y.saturating_add(r.h).saturating_add(pad).min(DASHBOARD_HEIGHT - CARD_PAD);
    DamageRect::new(x as i32, y as i32, right.saturating_sub(x), bottom.saturating_sub(y))
}

/// Partial interior-only swizzle for [`DamageRect`] regions (~20x-100x less memory traffic during
/// slider drags, status updates, and footer hovers). Uses exact 2 px rim + 4 corner SDF-box
/// exclusion so header/footer interior rects stay on the fast path; falls back safely to full
/// rounded-card swizzle if any rect ever touches the outer rim or rounded corners.
fn swizzle_dashboard_damage_rects(
    words: &[u32],
    out: &mut [u8],
    rects: &[DamageRect],
    premultiplied: bool,
) {
    let w = DASHBOARD_WIDTH as usize;
    let card_l = CARD_PAD as i32;
    let card_t = CARD_PAD as i32;
    let card_r = (DASHBOARD_WIDTH - CARD_PAD) as i32;
    let card_b = (DASHBOARD_HEIGHT - CARD_PAD) as i32;
    let rim_l = card_l + 2;
    let rim_t = card_t + 2;
    let rim_r = card_r - 2;
    let rim_b = card_b - 2;
    let r_ceil = (CARD_CORNER_RADIUS.ceil() as i32 + 2).min((card_b - card_t) / 2);
    let corner_l = card_l + r_ceil;
    let corner_r = card_r - r_ceil;
    let corner_t = card_t + r_ceil;
    let corner_b = card_b - r_ceil;

    for dr in rects {
        if dr.w == 0 || dr.h == 0 {
            continue;
        }
        let x0 = dr.x;
        let y0 = dr.y;
        let x1 = dr.x.saturating_add_unsigned(dr.w);
        let y1 = dr.y.saturating_add_unsigned(dr.h);
        let touches_rim = x0 < rim_l || y0 < rim_t || x1 > rim_r || y1 > rim_b;
        let touches_corner = (x0 < corner_l || x1 > corner_r) && (y0 < corner_t || y1 > corner_b);
        if touches_rim || touches_corner {
            swizzle_dashboard_rounded_rgba8(words, out, premultiplied);
            return;
        }
    }

    for dr in rects {
        if dr.w == 0 || dr.h == 0 {
            continue;
        }
        let x0 = dr.x as usize;
        let x1 = x0 + dr.w as usize;
        let y0 = dr.y as usize;
        let y1 = y0 + dr.h as usize;
        for y in y0..y1 {
            let row_word_off = y * w;
            let row_out_off = row_word_off * 4;
            swizzle_dashboard_interior_span(
                &words[row_word_off + x0..row_word_off + x1],
                &mut out[row_out_off + x0 * 4..row_out_off + x1 * 4],
                premultiplied,
            );
        }
    }
}

/// Fast corner-only rounded-card RGBA8 swizzle (mirrors `render.rs`: ~8.4x fewer `hypot()` calls
/// and `as_chunks_mut::<4>()` autovectorizable interior spans).
fn swizzle_dashboard_rounded_rgba8(words: &[u32], out: &mut [u8], premultiplied: bool) {
    let w = DASHBOARD_WIDTH as usize;
    let h = DASHBOARD_HEIGHT as usize;
    let card_l = CARD_PAD as usize;
    let card_t = CARD_PAD as usize;
    let card_r = w - CARD_PAD as usize;
    let card_b = h - CARD_PAD as usize;
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let half_w = (card_r - card_l) as f32 * 0.5;
    let half_h = (card_b - card_t) as f32 * 0.5;
    let r = CARD_CORNER_RADIUS;
    let r_ceil = (r.ceil() as usize + 2).min((card_b - card_t) / 2);

    out[..card_t * w * 4].fill(0);
    for y in card_t..card_b {
        let row_word_off = y * w;
        let row_out_off = row_word_off * 4;
        out[row_out_off..row_out_off + card_l * 4].fill(0);
        out[row_out_off + card_r * 4..row_out_off + w * 4].fill(0);

        let v_t = (y - card_t) as f32 / (card_b - card_t) as f32;
        let border_r =
            CARD_RIM_TOP[0] as f32 + (CARD_RIM_BOTTOM[0] as f32 - CARD_RIM_TOP[0] as f32) * v_t;
        let border_g =
            CARD_RIM_TOP[1] as f32 + (CARD_RIM_BOTTOM[1] as f32 - CARD_RIM_TOP[1] as f32) * v_t;
        let border_b =
            CARD_RIM_TOP[2] as f32 + (CARD_RIM_BOTTOM[2] as f32 - CARD_RIM_TOP[2] as f32) * v_t;

        let is_interior_row = y >= card_t + r_ceil && y < card_b - r_ceil;
        if is_interior_row {
            swizzle_dashboard_border_px(words[row_word_off + card_l], border_r, border_g, border_b, DASHBOARD_STRAIGHT_RIM_WEIGHT, premultiplied, &mut out[row_out_off + card_l * 4..row_out_off + (card_l + 1) * 4]);
            swizzle_dashboard_border_px(words[row_word_off + card_l + 1], border_r, border_g, border_b, DASHBOARD_STRAIGHT_RIM_INNER_WEIGHT, premultiplied, &mut out[row_out_off + (card_l + 1) * 4..row_out_off + (card_l + 2) * 4]);
            swizzle_dashboard_interior_span(
                &words[row_word_off + card_l + 2..row_word_off + card_r - 2],
                &mut out[row_out_off + (card_l + 2) * 4..row_out_off + (card_r - 2) * 4],
                premultiplied,
            );
            swizzle_dashboard_border_px(words[row_word_off + card_r - 2], border_r, border_g, border_b, DASHBOARD_STRAIGHT_RIM_INNER_WEIGHT, premultiplied, &mut out[row_out_off + (card_r - 2) * 4..row_out_off + (card_r - 1) * 4]);
            swizzle_dashboard_border_px(words[row_word_off + card_r - 1], border_r, border_g, border_b, DASHBOARD_STRAIGHT_RIM_WEIGHT, premultiplied, &mut out[row_out_off + (card_r - 1) * 4..row_out_off + card_r * 4]);
            continue;
        }

        let py = y as f32 + 0.5;
        let qy = (py - cy).abs() - (half_h - r);
        let in_vertical_border = y < card_t + 2 || y + 2 >= card_b;
        let mid_start = card_l + r_ceil;
        let mid_end = card_r - r_ceil;

        if mid_start < mid_end {
            swizzle_dashboard_sdf_span(words, out, row_word_off, row_out_off, card_l..mid_start, cx, half_w, r, qy, border_r, border_g, border_b, premultiplied);
            if in_vertical_border && (y == card_t || y + 1 == card_b) {
                for x in mid_start..mid_end {
                    swizzle_dashboard_border_px(
                        words[row_word_off + x],
                        border_r,
                        border_g,
                        border_b,
                        DASHBOARD_STRAIGHT_RIM_WEIGHT,
                        premultiplied,
                        &mut out[row_out_off + x * 4..row_out_off + (x + 1) * 4],
                    );
                }
            } else if in_vertical_border && (y == card_t + 1 || y + 2 == card_b) {
                for x in mid_start..mid_end {
                    swizzle_dashboard_border_px(
                        words[row_word_off + x],
                        border_r,
                        border_g,
                        border_b,
                        DASHBOARD_STRAIGHT_RIM_INNER_WEIGHT,
                        premultiplied,
                        &mut out[row_out_off + x * 4..row_out_off + (x + 1) * 4],
                    );
                }
            } else {
                swizzle_dashboard_interior_span(
                    &words[row_word_off + mid_start..row_word_off + mid_end],
                    &mut out[row_out_off + mid_start * 4..row_out_off + mid_end * 4],
                    premultiplied,
                );
            }
            swizzle_dashboard_sdf_span(words, out, row_word_off, row_out_off, mid_end..card_r, cx, half_w, r, qy, border_r, border_g, border_b, premultiplied);
        } else {
            swizzle_dashboard_sdf_span(words, out, row_word_off, row_out_off, card_l..card_r, cx, half_w, r, qy, border_r, border_g, border_b, premultiplied);
        }
    }
    out[card_b * w * 4..].fill(0);
    // 1 px straight-alpha edge-color bleed immediately outside the entire card perimeter
    // (straight edges and all 8 rounded-corner tangent junctions) wherever adjacent alpha > 0.
    // Premultiplied alpha keeps exterior pixels strictly [0, 0, 0, 0] for exact mipmap filtering.
    if !premultiplied {
        let top_dst = (card_t - 1) * w * 4;
        let top_src = card_t * w * 4;
        let bot_dst = card_b * w * 4;
        let bot_src = (card_b - 1) * w * 4;
        for x in card_l..card_r {
            if out[top_src + x * 4 + 3] > 0 {
                let off = top_dst + x * 4;
                out[off..off + 4].copy_from_slice(&[CARD_RIM_TOP[0], CARD_RIM_TOP[1], CARD_RIM_TOP[2], 0]);
            }
            if out[bot_src + x * 4 + 3] > 0 {
                let off = bot_dst + x * 4;
                out[off..off + 4].copy_from_slice(&[CARD_RIM_BOTTOM[0], CARD_RIM_BOTTOM[1], CARD_RIM_BOTTOM[2], 0]);
            }
        }
        let inv_h = 1.0 / (card_b - card_t) as f32;
        for y in card_t..card_b {
            let v_t = (y - card_t) as f32 * inv_h;
            let br = (CARD_RIM_TOP[0] as f32 + (CARD_RIM_BOTTOM[0] as f32 - CARD_RIM_TOP[0] as f32) * v_t + 0.5) as u8;
            let bg = (CARD_RIM_TOP[1] as f32 + (CARD_RIM_BOTTOM[1] as f32 - CARD_RIM_TOP[1] as f32) * v_t + 0.5) as u8;
            let bb = (CARD_RIM_TOP[2] as f32 + (CARD_RIM_BOTTOM[2] as f32 - CARD_RIM_TOP[2] as f32) * v_t + 0.5) as u8;
            let row_off = y * w * 4;
            if out[row_off + card_l * 4 + 3] > 0 {
                let off = row_off + (card_l - 1) * 4;
                out[off..off + 4].copy_from_slice(&[br, bg, bb, 0]);
            }
            if out[row_off + (card_r - 1) * 4 + 3] > 0 {
                let off = row_off + card_r * 4;
                out[off..off + 4].copy_from_slice(&[br, bg, bb, 0]);
            }
        }
    }
}

#[inline]
fn swizzle_dashboard_interior_span(src: &[u32], dst: &mut [u8], premultiplied: bool) {
    if premultiplied {
        for (&word, px) in src.iter().zip(dst.as_chunks_mut::<4>().0) {
            let r8 = ((word >> 16) & 0xFF) as u16;
            let g8 = ((word >> 8) & 0xFF) as u16;
            let b8 = (word & 0xFF) as u16;
            px[0] = ((r8 * 248 + 127) / 255) as u8;
            px[1] = ((g8 * 248 + 127) / 255) as u8;
            px[2] = ((b8 * 248 + 127) / 255) as u8;
            px[3] = 248;
        }
    } else {
        for (&word, px) in src.iter().zip(dst.as_chunks_mut::<4>().0) {
            px[0] = ((word >> 16) & 0xFF) as u8;
            px[1] = ((word >> 8) & 0xFF) as u8;
            px[2] = (word & 0xFF) as u8;
            px[3] = 248;
        }
    }
}

#[inline(always)]
fn swizzle_dashboard_border_px(
    word: u32,
    br: f32,
    bg: f32,
    bb: f32,
    weight: f32,
    premultiplied: bool,
    px: &mut [u8],
) {
    let inv = 1.0 - weight;
    let r = ((word >> 16) & 0xFF) as f32 * inv + br * weight;
    let g = ((word >> 8) & 0xFF) as f32 * inv + bg * weight;
    let b = (word & 0xFF) as f32 * inv + bb * weight;
    if premultiplied {
        const A: f32 = 248.0 / 255.0;
        px[0] = (r * A + 0.5).clamp(0.0, 255.0) as u8;
        px[1] = (g * A + 0.5).clamp(0.0, 255.0) as u8;
        px[2] = (b * A + 0.5).clamp(0.0, 255.0) as u8;
    } else {
        px[0] = (r + 0.5).clamp(0.0, 255.0) as u8;
        px[1] = (g + 0.5).clamp(0.0, 255.0) as u8;
        px[2] = (b + 0.5).clamp(0.0, 255.0) as u8;
    }
    px[3] = 248;
}

#[allow(clippy::too_many_arguments)]
fn swizzle_dashboard_sdf_span(
    words: &[u32],
    out: &mut [u8],
    row_word_off: usize,
    row_out_off: usize,
    xs: std::ops::Range<usize>,
    cx: f32,
    half_w: f32,
    r: f32,
    qy: f32,
    border_r: f32,
    border_g: f32,
    border_b: f32,
    premultiplied: bool,
) {
    const SUB: [f32; 4] = [-0.375, -0.125, 0.125, 0.375];
    let hw_r = half_w - r;
    for x in xs {
        let px = x as f32 + 0.5;
        let qx = (px - cx).abs() - hw_r;
        let qx_p = qx.max(0.0);
        let qy_p = qy.max(0.0);
        let outside_c = (qx_p * qx_p + qy_p * qy_p).sqrt() + qx.max(qy).min(0.0) - r;
        let off = row_out_off + x * 4;
        if outside_c >= 0.85 {
            if !premultiplied && outside_c < 2.35 {
                out[off] = (border_r + 0.5).clamp(0.0, 255.0) as u8;
                out[off + 1] = (border_g + 0.5).clamp(0.0, 255.0) as u8;
                out[off + 2] = (border_b + 0.5).clamp(0.0, 255.0) as u8;
                out[off + 3] = 0;
            } else {
                out[off..off + 4].fill(0);
            }
            continue;
        }
        let word = words[row_word_off + x];
        let src_r = ((word >> 16) & 0xFF) as f32;
        let src_g = ((word >> 8) & 0xFF) as f32;
        let src_b = (word & 0xFF) as f32;
        if outside_c <= -2.65 {
            if premultiplied {
                const A: f32 = 248.0 / 255.0;
                out[off] = (src_r * A + 0.5).clamp(0.0, 255.0) as u8;
                out[off + 1] = (src_g * A + 0.5).clamp(0.0, 255.0) as u8;
                out[off + 2] = (src_b * A + 0.5).clamp(0.0, 255.0) as u8;
            } else {
                out[off] = src_r as u8;
                out[off + 1] = src_g as u8;
                out[off + 2] = src_b as u8;
            }
            out[off + 3] = 248;
            continue;
        }
        let mut cov_sum = 0.0_f32;
        let mut rim_sum = 0.0_f32;
        for &sy in &SUB {
            let qy_s = qy + sy;
            let qy_sp = qy_s.max(0.0);
            let qy_sp2 = qy_sp * qy_sp;
            for &sx in &SUB {
                let qx_s = (px + sx - cx).abs() - hw_r;
                let qx_sp = qx_s.max(0.0);
                let o = (qx_sp * qx_sp + qy_sp2).sqrt() + qx_s.max(qy_s).min(0.0) - r;
                if o < 0.0 {
                    cov_sum += 1.0;
                    rim_sum += dashboard_sdf_rim_weight(o);
                }
            }
        }
        if cov_sum == 0.0 {
            if !premultiplied {
                out[off] = (border_r + 0.5).clamp(0.0, 255.0) as u8;
                out[off + 1] = (border_g + 0.5).clamp(0.0, 255.0) as u8;
                out[off + 2] = (border_b + 0.5).clamp(0.0, 255.0) as u8;
                out[off + 3] = 0;
            } else {
                out[off..off + 4].fill(0);
            }
            continue;
        }
        let cov = cov_sum * (1.0 / 16.0);
        let rim = (rim_sum / cov_sum).clamp(0.0, 1.0);
        let r8 = src_r * (1.0 - rim) + border_r * rim;
        let g8 = src_g * (1.0 - rim) + border_g * rim;
        let b8 = src_b * (1.0 - rim) + border_b * rim;
        let alpha_f = cov * (248.0 / 255.0);
        if premultiplied {
            out[off] = (r8 * alpha_f + 0.5).clamp(0.0, 255.0) as u8;
            out[off + 1] = (g8 * alpha_f + 0.5).clamp(0.0, 255.0) as u8;
            out[off + 2] = (b8 * alpha_f + 0.5).clamp(0.0, 255.0) as u8;
        } else {
            out[off] = (r8 + 0.5).clamp(0.0, 255.0) as u8;
            out[off + 1] = (g8 + 0.5).clamp(0.0, 255.0) as u8;
            out[off + 2] = (b8 + 0.5).clamp(0.0, 255.0) as u8;
        }
        out[off + 3] = (cov * 248.0 + 0.5) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_accurately_reflects_unapplied_applied_saved_and_error() {
        let saved = AppConfig::default().validated();
        let mut active = saved.clone();
        let mut state = DashboardState::new(&saved);

        assert_eq!(state.status(&active, &saved), PersistenceStatus::Saved);

        state.staged.overlay.position_meters[2] = -1.80;
        assert_eq!(
            state.status(&active, &saved),
            PersistenceStatus::UnappliedAndUnsaved
        );

        active = state.staged.clone();
        assert_eq!(
            state.status(&active, &saved),
            PersistenceStatus::AppliedNotSaved
        );

        state.last_save_error = true;
        assert_eq!(state.status(&active, &saved), PersistenceStatus::SaveFailed);

        // Changing fade_in_ms / fade_out_ms must also be detected by configs_match.
        state.last_save_error = false;
        let mut fade_diff = saved.clone();
        fade_diff.overlay.fade_in_ms = 0;
        assert!(!configs_match(&saved, &fade_diff));
        fade_diff.overlay.fade_in_ms = saved.overlay.fade_in_ms;
        fade_diff.overlay.fade_out_ms = 0;
        assert!(!configs_match(&saved, &fade_diff));
    }

    #[test]
    fn slider_drag_updates_staged_only_and_idle_pointer_triggers_zero_renders() {
        let cfg = AppConfig::default().validated();
        let mut state = DashboardState::new(&cfg);
        state.on_enter_tab();
        let _ = state.take_needs_render();

        let dist_spec = PLACEMENT_SLIDERS
            .iter()
            .find(|s| s.id == ControlId::SliderDistance)
            .unwrap();
        let mid_x = dist_spec.track_rect.x as f32 + dist_spec.track_rect.w as f32 * 0.5;
        let mid_y = dist_spec.track_rect.y as f32 + dist_spec.track_rect.h as f32 * 0.5;

        let a_down = state.handle_event(DashboardEvent::PointerDown { x: mid_x, y: mid_y });
        assert!(a_down.preview_xform_changed);
        assert!(a_down.should_render_dashboard);
        assert!(((-state.staged.overlay.position_meters[2]) - 1.75).abs() < 0.01);

        // Staying at the exact same slider value emits zero redundant renders.
        let _ = state.take_needs_render();
        let a_same = state.handle_event(DashboardEvent::PointerMove { x: mid_x, y: mid_y });
        assert!(!a_same.should_render_dashboard);
        assert!(!a_same.preview_xform_changed);

        // Releasing emits deferred HMD resize once (when auto_match_hmd_ppd is enabled).
        let a_up = state.handle_event(DashboardEvent::PointerUp { x: mid_x, y: mid_y });
        assert!(a_up.hmd_resize_pending);

        // NaN / Inf pointer move while dragging must be ignored safely without poisoning staged state.
        let before_z = state.staged.overlay.position_meters[2];
        let _ = state.handle_event(DashboardEvent::PointerDown { x: mid_x, y: mid_y });
        let a_nan = state.handle_event(DashboardEvent::PointerMove { x: f32::NAN, y: mid_y });
        assert!(!a_nan.preview_xform_changed);
        assert_eq!(state.staged.overlay.position_meters[2], before_z);

        // Hovering across tabs/buttons/sliders emits zero renders (no SetOverlayRaw flicker).
        let _ = state.handle_event(DashboardEvent::PointerUp { x: mid_x, y: mid_y });
        let _ = state.take_needs_render();
        let tab_x = TAB_PLACEMENT_BTN.rect.x as f32 + 10.0;
        let tab_y = TAB_PLACEMENT_BTN.rect.y as f32 + 10.0;
        let a_hover = state.handle_event(DashboardEvent::PointerMove { x: tab_x, y: tab_y });
        assert!(!a_hover.should_render_dashboard, "hover-only PointerMove must not trigger redraw");
        let a_tab = state.handle_event(DashboardEvent::PointerDown { x: tab_x, y: tab_y });
        assert!(!a_tab.should_render_dashboard);

        // Snapping back to exact default 0.85 m and 0.41 m matches AppConfig::default() cleanly.
        assert_eq!(snap_value(0.85, 0.50, 3.00, 0.05), 0.85);
        assert_eq!(snap_value(0.41, 0.25, 1.20, 0.01), 0.41);

        // PointerLeave with auto_match_hmd_ppd == false must NOT emit hmd_resize_pending.
        state.staged.overlay.auto_match_hmd_ppd = false;
        let _ = state.handle_event(DashboardEvent::PointerDown { x: mid_x, y: mid_y });
        let a_leave = state.handle_event(DashboardEvent::PointerLeave);
        assert!(!a_leave.hmd_resize_pending);
    }

    #[test]
    fn tabs_toggles_and_footer_buttons_stay_within_bounds_and_render_cleanly() {
        let cfg = AppConfig::default().validated();
        for btn in [
            TAB_PLACEMENT_BTN,
            TAB_APPEARANCE_BTN,
            TAB_ANIMATION_BTN,
            TAB_UPDATES_BTN,
        ]
            .into_iter()
            .chain(PLACEMENT_PRESETS)
            .chain(APPEARANCE_TOGGLES)
            .chain(BACKEND_BUTTONS)
            .chain(ANIM_STYLE_BUTTONS)
            .chain([ANIM_PREVIEW_BTN])
            .chain(UPDATE_BUTTONS)
            .chain(FOOTER_BUTTONS)
        {
            assert!(btn.rect.x + btn.rect.w <= DASHBOARD_WIDTH - CARD_PAD);
            assert!(btn.rect.y + btn.rect.h <= DASHBOARD_HEIGHT - CARD_PAD);
        }

        let mut state = DashboardState::new(&cfg);
        state.on_enter_tab();
        let mut renderer = DashboardRenderer::new();
        let bytes = renderer.render(&state, &cfg, &cfg, (cfg.overlay.width_px, cfg.overlay.height_px));
        assert_eq!(bytes.len(), (DASHBOARD_WIDTH as usize) * (DASHBOARD_HEIGHT as usize) * 4);
        assert_eq!(&bytes[0..4], &[0, 0, 0, 0]);
        let center = ((DASHBOARD_HEIGHT as usize / 2) * DASHBOARD_WIDTH as usize
            + DASHBOARD_WIDTH as usize / 2)
            * 4;
        assert!(bytes[center + 3] >= 240);
    }

    #[test]
    fn dirty_rect_render_matches_full_frame_render_bit_for_bit() {
        let saved = AppConfig::default().validated();
        let mut active = saved.clone();
        let mut state = DashboardState::new(&saved);
        state.on_enter_tab();

        let mut inc = DashboardRenderer::new();
        let res = (saved.overlay.width_px, saved.overlay.height_px);
        let _ = inc.render(&state, &active, &saved, res);

        let assert_parity = |inc: &mut DashboardRenderer,
                             state: &DashboardState,
                             active: &AppConfig,
                             saved: &AppConfig,
                             res: (u32, u32),
                             label: &str| {
            let inc_bytes = inc.render(state, active, saved, res).to_vec();
            let mut fresh = DashboardRenderer::new();
            let fresh_bytes = fresh.render(state, active, saved, res);
            assert_eq!(inc_bytes.as_slice(), fresh_bytes, "dirty-rect mismatch: {label}");
        };

        // 1. Saved -> UnappliedAndUnsaved (status badge + slider[2] + Apply + Save via partial path).
        let dist_y = PLACEMENT_SLIDERS[2].track_rect.y as f32 + 6.0;
        let _ = state.handle_event(DashboardEvent::PointerDown { x: 640.0, y: dist_y });
        assert_parity(&mut inc, &state, &active, &saved, res, "status transition drag");

        // 2. Pure single-slider drag across mid, t=0.0, t=1.0.
        let _ = state.handle_event(DashboardEvent::PointerMove { x: 480.0, y: dist_y });
        assert_parity(&mut inc, &state, &active, &saved, res, "slider drag mid");
        let _ = state.handle_event(DashboardEvent::PointerMove {
            x: PLACEMENT_SLIDERS[2].track_rect.x as f32,
            y: dist_y,
        });
        assert_parity(&mut inc, &state, &active, &saved, res, "slider drag t=0");
        let _ = state.handle_event(DashboardEvent::PointerMove {
            x: (PLACEMENT_SLIDERS[2].track_rect.x + PLACEMENT_SLIDERS[2].track_rect.w) as f32,
            y: dist_y,
        });
        assert_parity(&mut inc, &state, &active, &saved, res, "slider drag t=1");
        let _ = state.handle_event(DashboardEvent::PointerUp { x: 828.0, y: dist_y });

        // 3. Slider row 0 & row 5 + hover transition between sliders.
        let row0_y = PLACEMENT_SLIDERS[0].track_rect.y as f32 + 6.0;
        let _ = state.handle_event(DashboardEvent::PointerDown { x: 700.0, y: row0_y });
        assert_parity(&mut inc, &state, &active, &saved, res, "slider row 0");
        let row5_y = PLACEMENT_SLIDERS[5].track_rect.y as f32 + 6.0;
        let _ = state.handle_event(DashboardEvent::PointerDown { x: 600.0, y: row5_y });
        assert_parity(&mut inc, &state, &active, &saved, res, "slider row 5");
        let _ = state.handle_event(DashboardEvent::PointerUp { x: 600.0, y: row5_y });

        // 4. Slider release thumb shrink & AppliedNotSaved / SaveFailed status transitions.
        let apply_x = FOOTER_BUTTONS[3].rect.x as f32 + 20.0;
        let apply_y = FOOTER_BUTTONS[3].rect.y as f32 + 20.0;
        let _ = state.handle_event(DashboardEvent::PointerMove { x: apply_x, y: apply_y });
        assert_parity(&mut inc, &state, &active, &saved, res, "post-PointerUp release");
        active = state.staged.clone();
        assert_parity(&mut inc, &state, &active, &saved, res, "AppliedNotSaved");
        state.last_save_error = true;
        assert_parity(&mut inc, &state, &active, &saved, res, "SaveFailed");
        state.last_save_error = false;

        // 5. Subtitle live resolution change (widest 2048x1024 <-> narrow 256x96).
        assert_parity(&mut inc, &state, &active, &saved, (2048, 1024), "subtitle 2048x1024");
        assert_parity(&mut inc, &state, &active, &saved, (256, 96), "subtitle 256x96");

        // 6. Switch to Appearance tab and toggle Auto PPD, DND, Privacy, Autostart, Face Eyes.
        let tab_x = TAB_APPEARANCE_BTN.rect.x as f32 + 20.0;
        let tab_y = TAB_APPEARANCE_BTN.rect.y as f32 + 20.0;
        let _ = state.handle_event(DashboardEvent::PointerDown { x: tab_x, y: tab_y });
        assert_parity(&mut inc, &state, &active, &saved, res, "switch to Appearance");
        for btn in APPEARANCE_TOGGLES {
            let bx = btn.rect.x as f32 + 20.0;
            let by = btn.rect.y as f32 + 20.0;
            let _ = state.handle_event(DashboardEvent::PointerDown { x: bx, y: by });
            assert_parity(&mut inc, &state, &active, &saved, res, btn.label);
        }

        // 7. Backend selector live availability sync + partial-rect parity (enabled -> disabled -> fallback).
        use crate::platform::ActiveListenerBackend;
        state.set_backend_status(BackendStatus {
            active: Some(ActiveListenerBackend::WinRt),
            winrt_available: true,
            wpndb_available: true,
        });
        assert_parity(&mut inc, &state, &active, &saved, res, "backend status both available");

        // Click WinRT, then WpnDB, then Auto.
        for btn in [BACKEND_BUTTONS[1], BACKEND_BUTTONS[2], BACKEND_BUTTONS[0]] {
            let bx = btn.rect.x as f32 + 20.0;
            let by = btn.rect.y as f32 + 20.0;
            let _ = state.handle_event(DashboardEvent::PointerDown { x: bx, y: by });
            assert_parity(&mut inc, &state, &active, &saved, res, btn.label);
        }

        // Revoke WinRT (Dev Mode off) while active config preferred WinRT -> grayed-out + Fallback label.
        active.behavior.listener_backend = ListenerBackendMode::WinRt;
        state.staged.behavior.listener_backend = ListenerBackendMode::WinRt;
        state.set_backend_status(BackendStatus {
            active: Some(ActiveListenerBackend::WpnDb),
            winrt_available: false,
            wpndb_available: true,
        });
        assert_parity(&mut inc, &state, &active, &saved, res, "backend WinRT revoked fallback");

        // Verify disabled WinRT button renders muted gray (not blue accent) even when staged == WinRt.
        let winrt_btn = BACKEND_BUTTONS[1].rect;
        let sample_px = |buf: &[u8], x: u32, y: u32| -> [u8; 4] {
            let off = ((y as usize) * (DASHBOARD_WIDTH as usize) + (x as usize)) * 4;
            [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]
        };
        let disabled_fill = sample_px(inc.render(&state, &active, &saved, res), winrt_btn.x + 12, winrt_btn.y + 12);
        assert!(
            disabled_fill[2] < 60 && disabled_fill[2].abs_diff(disabled_fill[0]) < 15,
            "disabled WinRT button fill should be muted neutral gray, got {disabled_fill:?}"
        );

        // Apply changing active_backend_mode (WinRt -> Auto) with unchanged backend_status
        // transitions label from Fallback -> Active cleanly via partial DamageRect.
        state.staged.behavior.listener_backend = ListenerBackendMode::Auto;
        active.behavior.listener_backend = ListenerBackendMode::Auto;
        assert_parity(&mut inc, &state, &active, &saved, res, "Apply Fallback -> Active label parity");

        // Unavailable WinRT button must be strictly non-selectable (no state mutation, no redraw).
        let _ = state.take_needs_render();
        let act_disabled = state.handle_event(DashboardEvent::PointerDown {
            x: winrt_btn.x as f32 + 20.0,
            y: winrt_btn.y as f32 + 20.0,
        });
        assert!(!act_disabled.should_render_dashboard, "clicking disabled WinRT must be a no-op");
        assert_eq!(
            state.staged.behavior.listener_backend,
            ListenerBackendMode::Auto,
            "clicking disabled WinRT must not mutate staged backend"
        );
        assert!(inc.render_if_dirty(&state, &active, &saved, res).is_none());

        // All backends unavailable (`active: None`): all 3 buttons disabled and non-selectable.
        state.set_backend_status(BackendStatus {
            active: None,
            winrt_available: false,
            wpndb_available: false,
        });
        assert_parity(&mut inc, &state, &active, &saved, res, "all backends unavailable");
        for btn in BACKEND_BUTTONS {
            assert!(!state.is_control_enabled(btn.id));
            let _ = state.take_needs_render();
            let act = state.handle_event(DashboardEvent::PointerDown {
                x: btn.rect.x as f32 + 20.0,
                y: btn.rect.y as f32 + 20.0,
            });
            assert!(!act.should_render_dashboard, "disabled {} must be non-selectable", btn.label);
        }

        // Appearance -> Placement -> Appearance round-trip after backend status change on Placement.
        let place_x = TAB_PLACEMENT_BTN.rect.x as f32 + 20.0;
        let place_y = TAB_PLACEMENT_BTN.rect.y as f32 + 20.0;
        let _ = state.handle_event(DashboardEvent::PointerDown { x: place_x, y: place_y });
        assert_parity(&mut inc, &state, &active, &saved, res, "return to Placement");
        let _ = state.take_needs_render();
        assert!(state.set_backend_status(BackendStatus {
            active: Some(ActiveListenerBackend::WpnDb),
            winrt_available: false,
            wpndb_available: true,
        }));
        assert!(
            !state.take_needs_render(),
            "BackendStatusChanged on Placement tab must not mark needs_render"
        );
        assert!(inc.render_if_dirty(&state, &active, &saved, res).is_none());
        let _ = state.handle_event(DashboardEvent::PointerDown { x: tab_x, y: tab_y });
        assert_parity(&mut inc, &state, &active, &saved, res, "re-enter Appearance with updated status");

        // Animation tab DamageRect partial-render parity (tab switch, 3 sliders, 6 style buttons, preview toggle).
        let anim_x = TAB_ANIMATION_BTN.rect.x as f32 + 20.0;
        let anim_y = TAB_ANIMATION_BTN.rect.y as f32 + 20.0;
        let _ = state.handle_event(DashboardEvent::PointerDown { x: anim_x, y: anim_y });
        assert_parity(&mut inc, &state, &active, &saved, res, "switch to Animation tab");
        for slider in ANIMATION_SLIDERS {
            let sx = slider.track_rect.x as f32 + slider.track_rect.w as f32 * 0.4;
            let sy = slider.track_rect.y as f32 + 6.0;
            let _ = state.handle_event(DashboardEvent::PointerDown { x: sx, y: sy });
            let _ = state.handle_event(DashboardEvent::PointerUp { x: sx, y: sy });
            assert_parity(&mut inc, &state, &active, &saved, res, slider.label);
        }
        for btn in ANIM_STYLE_BUTTONS {
            let bx = btn.rect.x as f32 + 20.0;
            let by = btn.rect.y as f32 + 20.0;
            let _ = state.handle_event(DashboardEvent::PointerDown { x: bx, y: by });
            assert_parity(&mut inc, &state, &active, &saved, res, btn.label);
        }
        state.set_animation_preview_playing(true);
        assert_parity(&mut inc, &state, &active, &saved, res, "Animation preview playing");
        state.set_animation_preview_playing(false);
        assert_parity(&mut inc, &state, &active, &saved, res, "Animation preview stopped");

        // Manual Yaw pointer drag disables face_viewer; Defaults restores both autostart & face_viewer.
        let mut s2 = DashboardState::new(&saved);
        s2.on_enter_tab();
        let yaw_y = PLACEMENT_SLIDERS[4].track_rect.y as f32 + 6.0;
        let _ = s2.handle_event(DashboardEvent::PointerDown { x: 640.0, y: yaw_y });
        assert!(!s2.staged.overlay.face_viewer, "manual Yaw drag must disable face_viewer");
        assert!(!configs_match(&saved, &s2.staged));
        let _ = s2.handle_event(DashboardEvent::PointerUp { x: 640.0, y: yaw_y });
        s2.staged.behavior.autostart_with_steamvr = false;
        assert!(!configs_match(&saved, &s2.staged));
        let _ = s2.handle_event(DashboardEvent::PointerDown {
            x: FOOTER_BUTTONS[2].rect.x as f32 + 10.0,
            y: FOOTER_BUTTONS[2].rect.y as f32 + 10.0,
        });
        assert!(s2.staged.behavior.autostart_with_steamvr);
        assert!(s2.staged.overlay.face_viewer);

        // Updates tab DamageRect partial-render parity & disabled timing guard.
        let upd_x = TAB_UPDATES_BTN.rect.x as f32 + 20.0;
        let upd_y = TAB_UPDATES_BTN.rect.y as f32 + 20.0;
        let _ = state.handle_event(DashboardEvent::PointerDown { x: upd_x, y: upd_y });
        assert_parity(&mut inc, &state, &active, &saved, res, "switch to Updates tab");

        // Switch timing to Next Startup while enabled -> staged mutation.
        let next_btn = UPDATE_BUTTONS[3].rect;
        let _ = state.handle_event(DashboardEvent::PointerDown {
            x: next_btn.x as f32 + 20.0,
            y: next_btn.y as f32 + 20.0,
        });
        assert_eq!(state.staged.updates.install_timing, UpdateInstallTiming::NextStartup);
        assert_parity(&mut inc, &state, &active, &saved, res, "Updates Next Startup");

        // Disable Auto-Update -> timing buttons become grayed out and non-selectable.
        let off_btn = UPDATE_BUTTONS[1].rect;
        let _ = state.handle_event(DashboardEvent::PointerDown {
            x: off_btn.x as f32 + 20.0,
            y: off_btn.y as f32 + 20.0,
        });
        assert!(!state.staged.updates.enabled);
        assert!(!state.is_control_enabled(ControlId::UpdateSameStartup));
        assert!(!state.is_control_enabled(ControlId::UpdateNextStartup));
        assert_parity(&mut inc, &state, &active, &saved, res, "Updates Disabled");

        let same_btn = UPDATE_BUTTONS[2].rect;
        let _ = state.take_needs_render();
        let act_ignored = state.handle_event(DashboardEvent::PointerDown {
            x: same_btn.x as f32 + 20.0,
            y: same_btn.y as f32 + 20.0,
        });
        assert!(!act_ignored.should_render_dashboard);
        assert_eq!(state.staged.updates.install_timing, UpdateInstallTiming::NextStartup);

        // Live status transitions (Checking -> Downloading -> ReadyNextStartup -> Error).
        state.set_update_status(UpdateStatus::Checking);
        assert_parity(&mut inc, &state, &active, &saved, res, "Updates Checking");
        state.set_update_status(UpdateStatus::Downloading {
            version: "0.4.0".to_owned(),
            percent: 45,
        });
        assert_parity(&mut inc, &state, &active, &saved, res, "Updates Downloading");
        state.set_update_status(UpdateStatus::ReadyNextStartup {
            version: "0.4.0".to_owned(),
        });
        assert!(state.is_control_enabled(ControlId::UpdateInstallNow));
        assert_parity(&mut inc, &state, &active, &saved, res, "Updates ReadyNextStartup");
        state.set_update_status(UpdateStatus::Error {
            message: "Signing keys not pinned".to_owned(),
        });
        assert_parity(&mut inc, &state, &active, &saved, res, "Updates Error");
    }

    #[test]
    fn swizzle_damage_rects_handles_interior_corners_and_overflow() {
        let len = (DASHBOARD_WIDTH as usize) * (DASHBOARD_HEIGHT as usize);
        let words = vec![0x0011_2233u32; len];
        let mut out = vec![0xAAu8; len * 4];

        // Empty rects are no-ops.
        swizzle_dashboard_damage_rects(
            &words,
            &mut out,
            &[DamageRect::new(100, 100, 0, 10), DamageRect::new(100, 100, 10, 0)],
            false,
        );
        assert!(out.iter().all(|&b| b == 0xAA));

        // Status badge & footer button padded rects stay on the partial interior fast path.
        let badge = padded_damage(STATUS_BADGE_RECT, 4);
        let footer = padded_damage(FOOTER_BUTTONS[3].rect, 4);
        swizzle_dashboard_damage_rects(&words, &mut out, &[badge, footer], false);
        fn px_at(buf: &[u8], x: usize, y: usize) -> &[u8] {
            let off = (y * DASHBOARD_WIDTH as usize + x) * 4;
            &buf[off..off + 4]
        }
        assert_eq!(px_at(&out, 600, 40), &[0x11, 0x22, 0x33, 248]);
        assert_eq!(px_at(&out, 740, 660), &[0x11, 0x22, 0x33, 248]);
        // Untouched corner & center remain sentinel 0xAA.
        assert_eq!(px_at(&out, 0, 0), &[0xAA, 0xAA, 0xAA, 0xAA]);
        assert_eq!(px_at(&out, 500, 360), &[0xAA, 0xAA, 0xAA, 0xAA]);

        // Premultiplied interior fast path scales RGB by 248/255 accurately.
        out.fill(0xAA);
        swizzle_dashboard_damage_rects(&words, &mut out, &[badge], true);
        let exp_r = ((0x11u16 * 248 + 127) / 255) as u8;
        let exp_g = ((0x22u16 * 248 + 127) / 255) as u8;
        let exp_b = ((0x33u16 * 248 + 127) / 255) as u8;
        assert_eq!(px_at(&out, 600, 40), &[exp_r, exp_g, exp_b, 248]);
        assert_eq!(px_at(&out, 0, 0), &[0xAA, 0xAA, 0xAA, 0xAA]);

        // Corner-touching rect falls back cleanly to full rounded-card swizzle.
        out.fill(0xAA);
        swizzle_dashboard_damage_rects(&words, &mut out, &[DamageRect::new(10, 10, 20, 20)], false);
        assert_eq!(px_at(&out, 0, 0), &[0, 0, 0, 0]);
        assert_eq!(px_at(&out, 500, 360), &[0x11, 0x22, 0x33, 248]);

        // Huge u32 widths/heights must NOT wrap negative and panic; they fall back cleanly.
        for bad in [
            DamageRect::new(100, 100, 0xFFFF_FFF0, 10),
            DamageRect::new(100, 100, 0x8000_0000, 10),
            DamageRect::new(100, 100, 10, 0xFFFF_FFF0),
            DamageRect::new(100, 100, 10, 0x8000_0000),
        ] {
            out.fill(0xAA);
            swizzle_dashboard_damage_rects(&words, &mut out, &[bad], true);
            assert_eq!(px_at(&out, 0, 0), &[0, 0, 0, 0]);
            assert_eq!(px_at(&out, 500, 360), &[exp_r, exp_g, exp_b, 248]);
        }
    }

    #[test]
    fn dashboard_vertical_rim_matches_sdf_corner_band_seamlessly() {
        let w = DASHBOARD_WIDTH as usize;
        let h = DASHBOARD_HEIGHT as usize;
        let card_l = CARD_PAD as usize;
        let card_t = CARD_PAD as usize;
        let card_r = w - CARD_PAD as usize;
        let card_b = h - CARD_PAD as usize;
        let r_ceil = (CARD_CORNER_RADIUS.ceil() as usize + 2).min((h - CARD_PAD as usize * 2) / 2);
        let interior_top = card_t + r_ceil;
        let mid_start = card_l + r_ceil;
        let mid_end = card_r - r_ceil;
        let words = vec![0x0010_2030u32; w * h];
        let mut out = vec![0u8; w * h * 4];
        for premul in [false, true] {
            swizzle_dashboard_rounded_rgba8(&words, &mut out, premul);
            // Vertical outer & inner bevel seams.
            for border_x in [card_l, card_l + 1, card_r - 2, card_r - 1] {
                let sdf_off = ((interior_top - 1) * w + border_x) * 4;
                let str_off = (interior_top * w + border_x) * 4;
                for c in 0..4 {
                    let diff = out[sdf_off + c].abs_diff(out[str_off + c]);
                    assert!(
                        diff <= 1,
                        "dashboard vertical rim seam (premul={premul}) at x={border_x} ch={c}: sdf={} straight={}",
                        out[sdf_off + c],
                        out[str_off + c]
                    );
                }
            }
            // Horizontal outer & inner bevel seams.
            for border_y in [card_t, card_t + 1, card_b - 2, card_b - 1] {
                for (sdf_x, str_x) in [(mid_start - 1, mid_start), (mid_end, mid_end - 1)] {
                    let sdf_off = (border_y * w + sdf_x) * 4;
                    let str_off = (border_y * w + str_x) * 4;
                    for c in 0..4 {
                        let diff = out[sdf_off + c].abs_diff(out[str_off + c]);
                        assert!(
                            diff <= 1,
                            "dashboard horizontal rim seam (premul={premul}) at y={border_y} x={sdf_x}/{str_x} ch={c}: sdf={} straight={}",
                            out[sdf_off + c],
                            out[str_off + c]
                        );
                    }
                }
            }
            // Straight alpha bleeds rim RGB outside perimeter; premultiplied keeps [0, 0, 0, 0]
            // across all 4 exterior borders and satisfies R, G, B <= A for every pixel.
            if premul {
                for px in out.as_chunks::<4>().0 {
                    assert!(
                        px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3],
                        "premultiplied dashboard channel exceeded alpha: {px:?}"
                    );
                }
            }
            for x in card_l..card_r {
                if out[(card_t * w + x) * 4 + 3] > 0 {
                    let off = ((card_t - 1) * w + x) * 4;
                    assert_eq!(out[off + 3], 0);
                    if premul {
                        assert_eq!(&out[off..off + 4], &[0, 0, 0, 0]);
                    } else {
                        assert!(
                            out[off] > 0 && out[off + 2] > 0,
                            "missing top edge bleed at x={x}"
                        );
                    }
                }
                if premul {
                    let bot_off = (card_b * w + x) * 4;
                    assert_eq!(&out[bot_off..bot_off + 4], &[0, 0, 0, 0]);
                }
            }
            if premul {
                for y in card_t..card_b {
                    let left_off = (y * w + (card_l - 1)) * 4;
                    let right_off = (y * w + card_r) * 4;
                    assert_eq!(&out[left_off..left_off + 4], &[0, 0, 0, 0]);
                    assert_eq!(&out[right_off..right_off + 4], &[0, 0, 0, 0]);
                }
            }
        }
    }

    #[test]
    fn curvature_slider_requests_hmd_resize_only_when_auto_ppd_enabled() {
        let track = APPEARANCE_SLIDERS[2].track_rect;
        let y = track.y as f32 + track.h as f32 * 0.5;
        let x_start = track.x as f32 + track.w as f32 * 0.50;
        let x_end = track.x as f32 + track.w as f32 * 0.75;

        for auto_ppd in [true, false] {
            let mut cfg = AppConfig::default();
            cfg.overlay.auto_match_hmd_ppd = auto_ppd;
            let mut state = DashboardState::new(&cfg);
            state.tab = DashboardTab::Appearance;

            let down = state.handle_event(DashboardEvent::PointerDown { x: x_start, y });
            assert!(down.preview_xform_changed);
            assert!(!down.hmd_resize_pending, "resize defers until release");

            let drag = state.handle_event(DashboardEvent::PointerMove { x: x_end, y });
            assert!(drag.preview_xform_changed);
            assert!(!drag.hmd_resize_pending);

            let up = state.handle_event(DashboardEvent::PointerUp { x: x_end, y });
            assert_eq!(
                up.hmd_resize_pending, auto_ppd,
                "expected hmd_resize_pending={auto_ppd} on curvature release"
            );
        }
    }
}
