use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use fearless_simd::{Level, Simd, dispatch, i16x16, prelude::*, u8x32, u16x16, u32x8};
use nexa_render_core::{
    Bounds, ImageInstance, ImageResampling, OutputSelector, PaintKey, PanelInstance, PanelStyle,
    RenderNodeId, RenderOutputId, RenderWorld, SpatialRecord, TextAlign, TextInstance,
    TextRunHandle, TextStyle, TextureEvent, TextureFormat, TextureHandle, TextureMeta, ViewData,
    VisualState,
};
use nexa_render_cpu::{PreparedText, TexturePixelMirror, render_frame_with_background};

use crate::config::OverlayConfig;
use crate::notification::{AppIcon, Notification};
use crate::ui::layout::{
    CardLayout, PixelRect, app_accent_linear, app_monogram_into, format_relative_age_into,
    wrap_text_lines_into,
};

/// Performance and memory metrics for the last rendered frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct RenderFrameStats {
    pub render_count: u64,
    pub last_render_duration: Duration,
    pub width: u32,
    pub height: u32,
    pub rgba_payload_bytes: usize,
    pub cached_textures: usize,
}

/// Persistent offscreen notification renderer built directly on NexaEngine Embedded
/// (`nexa-render-core` + `nexa-render-cpu` + `nexa-font`).
///
/// Architectural guarantees:
/// - Zero window, winit event loop, softbuffer surface, or GPU device initialization.
/// - Zero gameplay ECS, Scene System, physics, audio, or networking dependency.
/// - Explicit render-on-demand: calling nothing while idle performs zero rendering.
/// - Reuses `RenderWorld`, `TexturePixelMirror`, `PreparedText`, CPU word buffer, and
///   RGBA8 output buffer across notifications so warm rasterization stays allocation-minimal.
pub struct EmbeddedNotificationRenderer {
    layout: CardLayout,
    base_opacity: f32,
    premultiplied_alpha: bool,
    sharpen_strength: f32,
    text_scale: f32,

    world: RenderWorld,
    textures: TexturePixelMirror,
    prepared_text: PreparedText,
    view: ViewData,

    // Persistent scene-graph-free render nodes mutated per notification.
    accent_node: RenderNodeId,
    icon_image_node: RenderNodeId,
    icon_monogram_node: RenderNodeId,
    body_line1_node: RenderNodeId,
    body_line2_node: RenderNodeId,

    // Persistent text runs updated in place.
    monogram_run: TextRunHandle,
    app_name_run: TextRunHandle,
    timestamp_run: TextRunHandle,
    title_run: TextRunHandle,
    body_line1_run: TextRunHandle,
    body_line2_run: TextRunHandle,

    // App icon textures mirrored into `TexturePixelMirror` keyed by `app_id`.
    icon_textures: HashMap<String, (TextureHandle, u64)>,

    // Preallocated pixel buffers (no per-render reallocation).
    cpu_words: Vec<u32>,
    rgba_out: Vec<u8>,
    /// L1-resident 3-row rolling scratch buffer (`3 * cas_row_stride`) for zero-alloc SIMD CPU CAS sharpening.
    /// Row stride is padded by +16 u32s (+64 B) so power-of-two widths like `w = 1024` never hit 4K aliasing.
    cas_rows: Vec<u32>,
    /// Cached CPU SIMD dispatch level detected once at construction (Rule 10: no per-frame ISA probe).
    simd_level: Level,
    /// When constructed or resized for an HMD's native PPD, remember `(w, h)` so `reconfigure` preserves it.
    hmd_matched_size: Option<(u32, u32)>,

    // Reusable scratch buffers for zero-allocation text wrapping, timestamps, and monograms.
    scratch_lines: Vec<String>,
    scratch_age: String,
    scratch_mono: String,

    // Cached visual state to avoid redundant mutations and Arc<str> churn on unchanged fields.
    last_accent: [f32; 4],
    icon_image_visible: bool,
    monogram_visible: bool,
    body1_visible: bool,
    body2_visible: bool,

    render_count: u64,
    last_render_duration: Duration,
}

// High-contrast WCAG AAA (>13:1) dark translucent slate palette for crisp VR legibility.
const CARD_TOP_LINEAR: [f32; 4] = [0.008, 0.012, 0.022, 1.0];
const CARD_BOTTOM_LINEAR: [f32; 4] = [0.005, 0.007, 0.013, 1.0];
const ICON_BOX_TOP_LINEAR: [f32; 4] = [0.024, 0.034, 0.058, 1.0];
const ICON_BOX_BOTTOM_LINEAR: [f32; 4] = [0.014, 0.020, 0.036, 1.0];
const ICON_BORDER_TOP: [f32; 4] = [0.16, 0.22, 0.34, 0.65];
const ICON_BORDER_BOTTOM: [f32; 4] = [0.03, 0.04, 0.07, 0.85];

// Subtle glass rim border color in sRGB bytes used on the outer 2.1px smooth bevel contour.
const CARD_BORDER_TOP_RGB: [u8; 3] = [116, 142, 184];
const CARD_BORDER_BOTTOM_RGB: [u8; 3] = [48, 62, 86];
/// Exact smoothstep rim blend weights matching `swizzle_sdf_span`'s 4x4 SSAA edge average
/// along the 2.1 px smooth bevel on straight borders (`[-1.0, 0.0]` and `[-2.0, -1.0]`).
const STRAIGHT_RIM_WEIGHT: f32 = 0.456_18;
const STRAIGHT_RIM_INNER_WEIGHT: f32 = 0.121_55;

#[inline(always)]
fn sdf_rim_weight(outside: f32) -> f32 {
    let t = ((outside + 2.1) / 2.1).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t) * 0.55
}

impl EmbeddedNotificationRenderer {
    /// Initialize a standalone offscreen notification renderer for `config`.
    pub fn new(config: &OverlayConfig) -> Self {
        Self::new_with_dimensions(
            config.width_px,
            config.height_px,
            config.corner_radius_px,
            config,
            None,
        )
    }

    /// Initialize directly at an HMD-PPD-matched `(width_px, height_px)` so startup avoids
    /// allocating and immediately replacing a default-sized buffer.
    pub fn new_for_hmd(width_px: u32, height_px: u32, config: &OverlayConfig) -> Self {
        let clamped_w = width_px.clamp(256, 2048);
        let clamped_h = height_px.clamp(96, 1024);
        let base_h = config.height_px.clamp(96, 1024) as f32;
        let radius_scale = clamped_h as f32 / base_h;
        let scaled_radius = if config.corner_radius_px.is_finite() {
            config.corner_radius_px * radius_scale
        } else {
            26.0 * radius_scale
        };
        Self::new_with_dimensions(
            clamped_w,
            clamped_h,
            scaled_radius,
            config,
            Some((clamped_w, clamped_h)),
        )
    }

    fn new_with_dimensions(
        width_px: u32,
        height_px: u32,
        corner_radius_px: f32,
        config: &OverlayConfig,
        hmd_matched_size: Option<(u32, u32)>,
    ) -> Self {
        let text_scale = if config.text_scale.is_finite() {
            config.text_scale.clamp(0.8, 1.5)
        } else {
            1.0
        };
        let sharpen_strength = if config.sharpen_strength.is_finite() {
            config.sharpen_strength.clamp(0.0, 1.0)
        } else {
            0.35
        };
        let layout = CardLayout::compute(width_px, height_px, corner_radius_px, text_scale);
        let base_opacity = if config.opacity.is_finite() {
            config.opacity.clamp(0.05, 1.0)
        } else {
            0.96
        };
        let pixel_count = (layout.target_w as usize) * (layout.target_h as usize);

        let mut world = RenderWorld::new();

        let card_node = world.create_node(spatial_from_rect(layout.card, true));
        let accent_node = world.create_node(spatial_from_rect(layout.accent_bar, true));
        let icon_box_node = world.create_node(spatial_from_rect(layout.icon_box, true));
        let icon_image_node = world.create_node(spatial_from_rect(layout.icon_image, false));
        let icon_monogram_node = world.create_node(spatial_from_rect(layout.icon_box, true));
        let app_name_node = world.create_node(spatial_from_rect(layout.app_name, true));
        let timestamp_node = world.create_node(spatial_from_rect(layout.timestamp, true));
        let title_node = world.create_node(spatial_from_rect(layout.title, true));
        let body_line1_node = world.create_node(spatial_from_rect(layout.body_line1, true));
        let body_line2_node = world.create_node(spatial_from_rect(layout.body_line2, false));

        // Base card panel: rendered hard-edged across the card rect by nexa-render-cpu,
        // then cleanly anti-aliased and alpha-masked into straight/premultiplied RGBA8 in
        // `swizzle_rounded_rgba8` so rounded corners have zero dark halos.
        world.set_panel(
            card_node,
            PanelInstance {
                style: PanelStyle {
                    radius: PanelStyle::HARD_EDGE_RADIUS,
                    top_color: CARD_TOP_LINEAR,
                    bottom_color: CARD_BOTTOM_LINEAR,
                    state: VisualState::Unfocused,
                    border_top_sides: None,
                    border_bottom: None,
                },
                paint_key: PaintKey { order: 0, layer: 0 },
            },
        );

        let default_accent = app_accent_linear("default");
        world.set_panel(
            accent_node,
            PanelInstance {
                style: PanelStyle {
                    radius: (layout.accent_bar.w as f32) * 0.5,
                    top_color: default_accent,
                    bottom_color: [
                        default_accent[0] * 0.72,
                        default_accent[1] * 0.72,
                        default_accent[2] * 0.72,
                        1.0,
                    ],
                    state: VisualState::Unfocused,
                    border_top_sides: None,
                    border_bottom: None,
                },
                paint_key: PaintKey { order: 1, layer: 0 },
            },
        );

        world.set_panel(
            icon_box_node,
            PanelInstance {
                style: PanelStyle {
                    radius: (layout.icon_box.w as f32) * 0.22,
                    top_color: ICON_BOX_TOP_LINEAR,
                    bottom_color: ICON_BOX_BOTTOM_LINEAR,
                    state: VisualState::Unfocused,
                    border_top_sides: Some(ICON_BORDER_TOP),
                    border_bottom: Some(ICON_BORDER_BOTTOM),
                },
                paint_key: PaintKey { order: 2, layer: 0 },
            },
        );

        let monogram_run = world.create_text_run(Arc::from("N"));
        let app_name_run = world.create_text_run(Arc::from(""));
        let timestamp_run = world.create_text_run(Arc::from("Now"));
        let title_run = world.create_text_run(Arc::from(""));
        let body_line1_run = world.create_text_run(Arc::from(""));
        let body_line2_run = world.create_text_run(Arc::from(""));

        world.set_text(
            icon_monogram_node,
            TextInstance {
                run: monogram_run,
                style: TextStyle {
                    font_size: layout.font_monogram,
                    color: [240, 246, 255, 255],
                    alignment: TextAlign::Center,
                },
                paint_key: PaintKey { order: 4, layer: 0 },
            },
        );
        world.set_text(
            app_name_node,
            TextInstance {
                run: app_name_run,
                style: TextStyle {
                    font_size: layout.font_app_name,
                    color: [176, 210, 255, 255],
                    alignment: TextAlign::Left,
                },
                paint_key: PaintKey { order: 5, layer: 0 },
            },
        );
        world.set_text(
            timestamp_node,
            TextInstance {
                run: timestamp_run,
                style: TextStyle {
                    font_size: layout.font_timestamp,
                    color: [168, 184, 206, 255],
                    alignment: TextAlign::Right,
                },
                paint_key: PaintKey { order: 6, layer: 0 },
            },
        );
        world.set_text(
            title_node,
            TextInstance {
                run: title_run,
                style: TextStyle {
                    font_size: layout.font_title,
                    color: [250, 252, 255, 255],
                    alignment: TextAlign::Left,
                },
                paint_key: PaintKey { order: 7, layer: 0 },
            },
        );
        world.set_text(
            body_line1_node,
            TextInstance {
                run: body_line1_run,
                style: TextStyle {
                    font_size: layout.font_body,
                    color: [234, 240, 248, 255],
                    alignment: TextAlign::Left,
                },
                paint_key: PaintKey { order: 8, layer: 0 },
            },
        );
        world.set_text(
            body_line2_node,
            TextInstance {
                run: body_line2_run,
                style: TextStyle {
                    font_size: layout.font_body,
                    color: [222, 230, 242, 255],
                    alignment: TextAlign::Left,
                },
                paint_key: PaintKey { order: 9, layer: 0 },
            },
        );

        world.sync_paint_index();

        Self {
            layout,
            base_opacity,
            premultiplied_alpha: config.premultiplied_alpha,
            sharpen_strength,
            text_scale,
            world,
            textures: TexturePixelMirror::new(),
            prepared_text: PreparedText::default(),
            view: ViewData {
                origin: [0.0, 0.0],
                size: [layout.target_w as f32, layout.target_h as f32],
            },
            accent_node,
            icon_image_node,
            icon_monogram_node,
            body_line1_node,
            body_line2_node,
            monogram_run,
            app_name_run,
            timestamp_run,
            title_run,
            body_line1_run,
            body_line2_run,
            icon_textures: HashMap::new(),
            cpu_words: vec![0u32; pixel_count],
            rgba_out: vec![0u8; pixel_count * 4],
            cas_rows: vec![0u32; cas_row_stride(layout.target_w as usize) * 3],
            simd_level: Level::new(),
            hmd_matched_size,
            scratch_lines: vec![String::with_capacity(128), String::with_capacity(128)],
            scratch_age: String::with_capacity(16),
            scratch_mono: String::with_capacity(8),
            last_accent: default_accent,
            icon_image_visible: false,
            monogram_visible: true,
            body1_visible: true,
            body2_visible: false,
            render_count: 0,
            last_render_duration: Duration::ZERO,
        }
    }

    /// Resize the offscreen renderer once on HMD connect when `auto_match_hmd_ppd` is active.
    /// Scales the configured corner radius proportionally to the HMD-matched height.
    pub fn resize_for_hmd(&mut self, width_px: u32, height_px: u32, config: &OverlayConfig) {
        let clamped_w = width_px.clamp(256, 2048);
        let clamped_h = height_px.clamp(96, 1024);
        if (clamped_w, clamped_h) == self.dimensions() {
            return;
        }
        let prev_count = self.render_count;
        let prev_dur = self.last_render_duration;
        *self = Self::new_for_hmd(clamped_w, clamped_h, config);
        self.render_count = prev_count;
        self.last_render_duration = prev_dur;
    }

    /// Release an evicted application icon's texture slot from both `RenderWorld`
    /// and `TexturePixelMirror` to keep memory strictly bounded.
    pub fn evict_icon(&mut self, app_id: &str) {
        if let Some((handle, _)) = self.icon_textures.remove(app_id) {
            self.world.destroy_texture(handle);
            self.textures.apply(&[TextureEvent::Remove(handle)]);
        }
    }

    /// Update overlay visual parameters if configuration changed.
    ///
    /// Changing dimensions, corner radius, or text scale rebuilds the offscreen buffers and
    /// `RenderWorld` cleanly; cached icons are re-bound automatically from `IconCache` on the
    /// next render.
    pub fn reconfigure(&mut self, config: &OverlayConfig) {
        self.base_opacity = if config.opacity.is_finite() {
            config.opacity.clamp(0.05, 1.0)
        } else {
            0.96
        };
        self.premultiplied_alpha = config.premultiplied_alpha;
        self.sharpen_strength = if config.sharpen_strength.is_finite() {
            config.sharpen_strength.clamp(0.0, 1.0)
        } else {
            0.35
        };
        let new_scale = if config.text_scale.is_finite() {
            config.text_scale.clamp(0.8, 1.5)
        } else {
            1.0
        };
        if let Some((hmd_w, hmd_h)) = self.hmd_matched_size
            && config.auto_match_hmd_ppd
        {
            let base_h = config.height_px.clamp(96, 1024) as f32;
            let radius_scale = hmd_h as f32 / base_h;
            let scaled_radius = if config.corner_radius_px.is_finite() {
                config.corner_radius_px * radius_scale
            } else {
                26.0 * radius_scale
            };
            let new_layout = CardLayout::compute(hmd_w, hmd_h, scaled_radius, new_scale);
            if new_layout.target_w != self.layout.target_w
                || new_layout.target_h != self.layout.target_h
                || (new_layout.corner_radius - self.layout.corner_radius).abs() > 0.01
                || (new_scale - self.text_scale).abs() > 0.001
            {
                let prev_count = self.render_count;
                let prev_dur = self.last_render_duration;
                *self = Self::new_for_hmd(hmd_w, hmd_h, config);
                self.render_count = prev_count;
                self.last_render_duration = prev_dur;
            }
            return;
        }
        let new_layout = CardLayout::compute(
            config.width_px,
            config.height_px,
            config.corner_radius_px,
            new_scale,
        );
        if new_layout.target_w != self.layout.target_w
            || new_layout.target_h != self.layout.target_h
            || (new_layout.corner_radius - self.layout.corner_radius).abs() > 0.01
            || (new_scale - self.text_scale).abs() > 0.001
            || self.hmd_matched_size.is_some()
        {
            let prev_count = self.render_count;
            let prev_dur = self.last_render_duration;
            *self = Self::new(config);
            self.render_count = prev_count;
            self.last_render_duration = prev_dur;
        }
    }

    /// Render a notification card on demand into the internal preallocated RGBA8 buffer.
    ///
    /// Returns a read-only borrow of the tightly packed RGBA8 pixels (`width * height * 4` bytes)
    /// suitable for direct submission to OpenVR `SetOverlayRaw`.
    pub fn render_notification(
        &mut self,
        notification: &Notification,
        icon: Option<&AppIcon>,
        now_system: SystemTime,
    ) -> &[u8] {
        let start = Instant::now();
        let mut world_order_dirty = false;

        // 1. Update accent stripe color only when the application's accent changes.
        let accent = app_accent_linear(&notification.app_id);
        if accent != self.last_accent {
            self.last_accent = accent;
            self.world.set_panel(
                self.accent_node,
                PanelInstance {
                    style: PanelStyle {
                        radius: (self.layout.accent_bar.w as f32) * 0.5,
                        top_color: accent,
                        bottom_color: [accent[0] * 0.72, accent[1] * 0.72, accent[2] * 0.72, 1.0],
                        state: VisualState::Unfocused,
                        border_top_sides: None,
                        border_bottom: None,
                    },
                    paint_key: PaintKey { order: 1, layer: 0 },
                },
            );
            world_order_dirty = true;
        }

        // 2. Bind cached notification/app icon texture (zero-copy Arc adoption) or fallback monogram.
        if let Some(icon) = icon {
            let texture_key = notification
                .icon_key
                .as_deref()
                .unwrap_or(&notification.app_id);
            let handle = self.ensure_icon_texture(texture_key, icon);
            if !self.icon_image_visible {
                self.world.update_node(
                    self.icon_image_node,
                    spatial_from_rect(self.layout.icon_image, true),
                );
                self.icon_image_visible = true;
            }
            let needs_image_bind = self
                .world
                .images
                .get(self.icon_image_node)
                .is_none_or(|img| img.texture != handle);
            if needs_image_bind {
                self.world.set_image(
                    self.icon_image_node,
                    ImageInstance {
                        texture: handle,
                        resampling: ImageResampling::default(),
                        paint_key: PaintKey { order: 3, layer: 0 },
                    },
                );
                world_order_dirty = true;
            }
            if self.monogram_visible {
                self.world.update_node(
                    self.icon_monogram_node,
                    spatial_from_rect(self.layout.icon_box, false),
                );
                self.monogram_visible = false;
            }
        } else {
            if self.icon_image_visible {
                self.world.update_node(
                    self.icon_image_node,
                    spatial_from_rect(self.layout.icon_image, false),
                );
                self.icon_image_visible = false;
            }
            app_monogram_into(&notification.app_name, &mut self.scratch_mono);
            set_text_run_if_changed(&mut self.world, self.monogram_run, &self.scratch_mono);
            if !self.monogram_visible {
                self.world.update_node(
                    self.icon_monogram_node,
                    spatial_from_rect(self.layout.icon_box, true),
                );
                self.monogram_visible = true;
            }
        }

        // 3. Wrap & clip text runs cleanly using preallocated scratch buffers (zero temp Vec/String allocs).
        let app_used = wrap_text_lines_into(
            &notification.app_name,
            self.layout.max_app_cells,
            1,
            &mut self.scratch_lines,
        );
        let app_text = if app_used > 0 {
            self.scratch_lines[0].as_str()
        } else {
            ""
        };
        set_text_run_if_changed(&mut self.world, self.app_name_run, app_text);

        format_relative_age_into(notification.created_at, now_system, &mut self.scratch_age);
        set_text_run_if_changed(&mut self.world, self.timestamp_run, &self.scratch_age);

        let title_source = if notification.title.is_empty() {
            notification.app_name.as_str()
        } else {
            notification.title.as_str()
        };
        let title_used = wrap_text_lines_into(
            title_source,
            self.layout.max_title_cells,
            1,
            &mut self.scratch_lines,
        );
        let title_text = if title_used > 0 {
            self.scratch_lines[0].as_str()
        } else {
            ""
        };
        set_text_run_if_changed(&mut self.world, self.title_run, title_text);

        let body_used = wrap_text_lines_into(
            &notification.body,
            self.layout.max_body_cells,
            2,
            &mut self.scratch_lines,
        );
        let (b1, b2, show_b1, show_b2) = match body_used {
            0 => ("", "", false, false),
            1 => (self.scratch_lines[0].as_str(), "", true, false),
            _ => (
                self.scratch_lines[0].as_str(),
                self.scratch_lines[1].as_str(),
                true,
                true,
            ),
        };
        set_text_run_if_changed(&mut self.world, self.body_line1_run, b1);
        set_text_run_if_changed(&mut self.world, self.body_line2_run, b2);
        if self.body1_visible != show_b1 {
            self.world.update_node(
                self.body_line1_node,
                spatial_from_rect(self.layout.body_line1, show_b1),
            );
            self.body1_visible = show_b1;
        }
        if self.body2_visible != show_b2 {
            self.world.update_node(
                self.body_line2_node,
                spatial_from_rect(self.layout.body_line2, show_b2),
            );
            self.body2_visible = show_b2;
        }

        if world_order_dirty {
            self.world.sync_paint_index();
        }

        // 4. Execute NexaEngine CPU raster pass into preallocated word buffer.
        //    `background: None` skips a redundant 1 MiB memset because `card_node`
        //    (HARD_EDGE_RADIUS, opacity = 1.0) overwrites 100% of the card interior
        //    and `swizzle_rounded_rgba8` zeroes every pixel outside the card.
        let mut target = nexa_render_cpu::FrameTarget {
            buffer: &mut self.cpu_words,
            width: self.layout.target_w,
            height: self.layout.target_h,
        };
        render_frame_with_background(
            &self.world,
            &self.textures,
            &mut target,
            &self.view,
            &[],
            RenderOutputId::PRIMARY,
            &mut self.prepared_text,
            None,
        );

        // 5. Optional zero-alloc edge-clamped 3x3 CPU Contrast-Adaptive Sharpening (CAS)
        //    inside the card interior to pre-compensate SteamVR's single bilinear filter tap
        //    without ringing halos or touching transparent corner alpha.
        if self.sharpen_strength > 0.0 {
            apply_cas_sharpen(
                self.simd_level,
                &mut self.cpu_words,
                &mut self.cas_rows,
                self.layout.target_w,
                self.layout.target_h,
                self.layout.card,
                self.sharpen_strength,
            );
        }

        // 6. Convert `0x00RRGGBB` CPU words to transparent rounded-card RGBA8 with zero halos.
        // Premultiplied SteamVR overlays drive opacity strictly via `SetOverlayAlpha` on the
        // compositor so opacity slider drags cost zero CPU re-renders and avoid opacity^2 dimming.
        let swizzle_opacity = if self.premultiplied_alpha {
            1.0
        } else {
            self.base_opacity
        };
        swizzle_rounded_rgba8(
            &self.cpu_words,
            &mut self.rgba_out,
            self.layout.target_w,
            self.layout.target_h,
            self.layout.card,
            self.layout.corner_radius,
            swizzle_opacity,
            self.premultiplied_alpha,
        );

        self.render_count += 1;
        self.last_render_duration = start.elapsed();
        &self.rgba_out
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.layout.target_w, self.layout.target_h)
    }

    pub fn rgba_bytes(&self) -> &[u8] {
        &self.rgba_out
    }

    pub fn stats(&self) -> RenderFrameStats {
        RenderFrameStats {
            render_count: self.render_count,
            last_render_duration: self.last_render_duration,
            width: self.layout.target_w,
            height: self.layout.target_h,
            rgba_payload_bytes: self.rgba_out.len(),
            cached_textures: self.icon_textures.len(),
        }
    }

    /// Cold diagnostic helper: write the current RGBA8 offscreen buffer to a PNG file.
    pub fn save_preview_png(&self, path: &Path) -> Result<(), String> {
        let img = image::RgbaImage::from_raw(
            self.layout.target_w,
            self.layout.target_h,
            self.rgba_out.clone(),
        )
        .ok_or_else(|| "RGBA buffer dimensions mismatch".to_owned())?;
        img.save(path).map_err(|e| e.to_string())
    }

    fn ensure_icon_texture(&mut self, app_id: &str, icon: &AppIcon) -> TextureHandle {
        if let Some(&(handle, rev)) = self.icon_textures.get(app_id)
            && rev == icon.revision
        {
            return handle;
        }
        if let Some((old_handle, _)) = self.icon_textures.remove(app_id) {
            self.world.destroy_texture(old_handle);
            self.textures.apply(&[TextureEvent::Remove(old_handle)]);
        }

        // `AppIcon` constructors apply concentric rounded/circular corner masks once at decode or
        // creation time, so every texture upload adopts `icon.bgra` with guaranteed zero-copy sharing.
        let handle = self.world.create_texture(TextureMeta {
            format: TextureFormat::Bgra8Unorm,
            width: icon.width,
            height: icon.height,
            opaque: false,
        });
        self.textures.apply(&[TextureEvent::Upload {
            texture: handle,
            format: TextureFormat::Bgra8Unorm,
            width: icon.width,
            height: icon.height,
            opaque: false,
            data: Arc::clone(&icon.bgra),
        }]);
        self.icon_textures
            .insert(app_id.to_owned(), (handle, icon.revision));
        handle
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

/// Row stride for the 3-row CAS ring buffer: padded by +16 `u32`s (+64 bytes = 1 cache line)
/// so power-of-two widths like `w = 1024` (4096 B) never suffer 4K-aliasing penalties between
/// `prev_row`, `curr_row`, `next_row`, and `out_row`.
#[inline(always)]
const fn cas_row_stride(width: usize) -> usize {
    width + 16
}

/// Zero-allocation, branchless, edge-clamped 5-tap SIMD CPU sharpening inside `card`.
///
/// Uses a preallocated 3-row rolling buffer (`3 * cas_row_stride(width)` words, ~12 KiB L1-resident)
/// and `fearless_simd` runtime ISA dispatch (`Level` cached once on renderer construction; AVX2
/// processes 8 RGBA pixels = 32 channels per iteration via incremental `u8x32` -> `i16x16` Q5
/// accumulation keeping peak live YMM usage <= 12 registers with zero stack spills).
/// Strict `[min_neighbor, max_neighbor]` clamping in `u8x32` guarantees zero ringing overshoot or
/// halos while sharpening pure white text evenly across all RGB channels.
fn apply_cas_sharpen(
    simd_level: Level,
    words: &mut [u32],
    cas_rows: &mut [u32],
    width: u32,
    height: u32,
    card: PixelRect,
    strength: f32,
) {
    if !strength.is_finite() || strength <= 0.0 {
        return;
    }
    let w = width as usize;
    let h = height as usize;
    let stride = cas_row_stride(w);
    let Some(total_px) = w.checked_mul(h) else {
        return;
    };
    let Some(scratch_needed) = stride.checked_mul(3) else {
        return;
    };
    if w < 3 || h < 3 || words.len() < total_px || cas_rows.len() < scratch_needed {
        return;
    }
    let card_l = card.x as usize;
    let card_t = card.y as usize;
    let card_r = card.x.saturating_add(card.w).min(width) as usize;
    let card_b = card.y.saturating_add(card.h).min(height) as usize;
    if card_r.saturating_sub(card_l) < 3 || card_b.saturating_sub(card_t) < 3 {
        return;
    }

    // Fixed-point Q5 gain (range 1..=24; max |delta4 * gain_q5| = 1020 * 24 = 24,480 < i16::MAX).
    // 0.35 -> 8 (0.25x unsharp), 1.0 -> 24 (0.75x unsharp).
    let gain_q5 = (strength.clamp(0.0, 1.0) * 24.0 + 0.5) as i16;
    if gain_q5 <= 0 {
        return;
    }

    dispatch!(simd_level, simd => {
        apply_cas_sharpen_simd(
            simd, words, cas_rows, w, stride, card_l, card_t, card_r, card_b, gain_q5,
        );
    });
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn apply_cas_sharpen_simd<S: Simd>(
    simd: S,
    words: &mut [u32],
    cas_rows: &mut [u32],
    w: usize,
    stride: usize,
    card_l: usize,
    card_t: usize,
    card_r: usize,
    card_b: usize,
    gain_q5: i16,
) {
    let gain_v = i16x16::splat(simd, gain_q5);
    let round_v = i16x16::splat(simd, 64);
    let zero_v = i16x16::splat(simd, 0);
    let max255_v = i16x16::splat(simd, 255);

    // Seed rolling ring buffer with the first two card rows (`card_t` and `card_t + 1`).
    cas_rows[card_l..card_r].copy_from_slice(&words[card_t * w + card_l..card_t * w + card_r]);
    cas_rows[stride + card_l..stride + card_r]
        .copy_from_slice(&words[(card_t + 1) * w + card_l..(card_t + 1) * w + card_r]);

    let mut prev_slot = 0usize;
    let mut curr_slot = 1usize;
    let mut next_slot = 2usize;

    let x_start = card_l + 1;
    let x_end = card_r - 1;

    for y in (card_t + 1)..(card_b - 1) {
        let next_src = (y + 1) * w;
        let next_off = next_slot * stride;
        cas_rows[next_off + card_l..next_off + card_r]
            .copy_from_slice(&words[next_src + card_l..next_src + card_r]);

        let prev_off = prev_slot * stride;
        let curr_off = curr_slot * stride;
        let dst_row = y * w;

        let prev_row = &cas_rows[prev_off..prev_off + card_r];
        let curr_row = &cas_rows[curr_off..curr_off + card_r];
        let next_row = &cas_rows[next_off..next_off + card_r];
        let out_row = &mut words[dst_row..dst_row + card_r];

        // Main branchless SIMD vector loop: 8 RGBA pixels (32 bytes) per iteration.
        // Incremental neighbor accumulation keeps only 6 live data YMMs (+ 4 constant YMMs = 10-12
        // peak live YMMs <= 16 architectural AVX2 registers -> zero stack spills) and avoids
        // widening `min_u8` / `max_u8` (5 widens instead of 7).
        let mut x = x_start;
        while x + 8 <= x_end {
            let c_u8 = u32x8::from_slice(simd, &curr_row[x..x + 8]).to_bytes();
            let mut min_u8 = c_u8;
            let mut max_u8 = c_u8;
            let (c_lo, c_hi) = widen_u8x32_to_i16x16(simd, c_u8);

            let n_u8 = u32x8::from_slice(simd, &prev_row[x..x + 8]).to_bytes();
            min_u8 = min_u8.min(n_u8);
            max_u8 = max_u8.max(n_u8);
            let (mut sum_lo, mut sum_hi) = widen_u8x32_to_i16x16(simd, n_u8);

            let s_u8 = u32x8::from_slice(simd, &next_row[x..x + 8]).to_bytes();
            min_u8 = min_u8.min(s_u8);
            max_u8 = max_u8.max(s_u8);
            let (t_lo, t_hi) = widen_u8x32_to_i16x16(simd, s_u8);
            sum_lo += t_lo;
            sum_hi += t_hi;

            let w_u8 = u32x8::from_slice(simd, &curr_row[x - 1..x + 7]).to_bytes();
            min_u8 = min_u8.min(w_u8);
            max_u8 = max_u8.max(w_u8);
            let (t_lo, t_hi) = widen_u8x32_to_i16x16(simd, w_u8);
            sum_lo += t_lo;
            sum_hi += t_hi;

            let e_u8 = u32x8::from_slice(simd, &curr_row[x + 1..x + 9]).to_bytes();
            min_u8 = min_u8.min(e_u8);
            max_u8 = max_u8.max(e_u8);
            let (t_lo, t_hi) = widen_u8x32_to_i16x16(simd, e_u8);
            sum_lo += t_lo;
            sum_hi += t_hi;

            // Clamp to [0, 255] in i16x16 before truncating `narrow_u16x16`, then clamp to
            // exact `[min_u8, max_u8]` in `u8x32`. Because `0 <= min_u8 <= max_u8 <= 255`,
            // `clamp(clamp(v, 0, 255), min, max) == clamp(v, min, max)` for all integers `v`.
            let out_lo = cas_half_i16x16(simd, c_lo, sum_lo, gain_v, round_v, zero_v, max255_v);
            let out_hi = cas_half_i16x16(simd, c_hi, sum_hi, gain_v, round_v, zero_v, max255_v);

            let packed_u8 = simd.narrow_u16x16(
                u16x16::from_bytes(out_lo.to_bytes()),
                u16x16::from_bytes(out_hi.to_bytes()),
            );
            let clamped_u8 = packed_u8.max(min_u8).min(max_u8);
            let packed_u32 = u32x8::from_bytes(clamped_u8);
            packed_u32.store_slice(&mut out_row[x..x + 8]);
            x += 8;
        }

        // Scalar tail (< 8 pixels per row) using the exact same Q5 fixed-point math across all 4 bytes
        // for 32-bit bit-for-bit parity with the SIMD vector loop.
        while x < x_end {
            out_row[x] = cas_word_q5(
                curr_row[x],
                prev_row[x],
                next_row[x],
                curr_row[x - 1],
                curr_row[x + 1],
                gain_q5,
            );
            x += 1;
        }

        let old_prev = prev_slot;
        prev_slot = curr_slot;
        curr_slot = next_slot;
        next_slot = old_prev;
    }
}

#[inline(always)]
fn widen_u8x32_to_i16x16<S: Simd>(simd: S, v: u8x32<S>) -> (i16x16<S>, i16x16<S>) {
    let (lo, hi) = simd.widen_u8x32(v);
    (i16x16::from_bytes(lo.to_bytes()), i16x16::from_bytes(hi.to_bytes()))
}

#[inline(always)]
fn cas_half_i16x16<S: Simd>(
    simd: S,
    c: i16x16<S>,
    sum_neighbors: i16x16<S>,
    gain_v: i16x16<S>,
    round_v: i16x16<S>,
    zero_v: i16x16<S>,
    max255_v: i16x16<S>,
) -> i16x16<S> {
    let delta4 = simd.shl_i16x16(c, 2) - sum_neighbors;
    let adjust = simd.shr_i16x16(delta4 * gain_v + round_v, 7);
    (c + adjust).max(zero_v).min(max255_v)
}

#[inline(always)]
fn cas_word_q5(c: u32, n: u32, s: u32, w: u32, e: u32, gain_q5: i16) -> u32 {
    let a = cas_channel_q5(
        ((c >> 24) & 0xFF) as u8,
        ((n >> 24) & 0xFF) as u8,
        ((s >> 24) & 0xFF) as u8,
        ((w >> 24) & 0xFF) as u8,
        ((e >> 24) & 0xFF) as u8,
        gain_q5,
    );
    let r = cas_channel_q5(
        ((c >> 16) & 0xFF) as u8,
        ((n >> 16) & 0xFF) as u8,
        ((s >> 16) & 0xFF) as u8,
        ((w >> 16) & 0xFF) as u8,
        ((e >> 16) & 0xFF) as u8,
        gain_q5,
    );
    let g = cas_channel_q5(
        ((c >> 8) & 0xFF) as u8,
        ((n >> 8) & 0xFF) as u8,
        ((s >> 8) & 0xFF) as u8,
        ((w >> 8) & 0xFF) as u8,
        ((e >> 8) & 0xFF) as u8,
        gain_q5,
    );
    let b = cas_channel_q5(
        (c & 0xFF) as u8,
        (n & 0xFF) as u8,
        (s & 0xFF) as u8,
        (w & 0xFF) as u8,
        (e & 0xFF) as u8,
        gain_q5,
    );
    (a << 24) | (r << 16) | (g << 8) | b
}

#[inline(always)]
fn cas_channel_q5(c: u8, n: u8, s: u8, w: u8, e: u8, gain_q5: i16) -> u32 {
    let min_v = i16::from(c.min(n).min(s).min(w).min(e));
    let max_v = i16::from(c.max(n).max(s).max(w).max(e));
    let ci = i16::from(c);
    let sum_neighbors = i16::from(n) + i16::from(s) + i16::from(w) + i16::from(e);
    let delta4 = (ci << 2) - sum_neighbors;
    let adjust = (delta4 * gain_q5 + 64) >> 7;
    (ci + adjust).clamp(min_v, max_v) as u32
}

/// Pure-scalar reference CAS sharpening pass over `card` using `cas_word_q5`.
/// Used by unit tests (exact parity oracle) and isolated microbenchmarks.
fn apply_cas_sharpen_scalar(
    words: &mut [u32],
    cas_rows: &mut [u32],
    width: u32,
    height: u32,
    card: PixelRect,
    strength: f32,
) {
    if !strength.is_finite() || strength <= 0.0 {
        return;
    }
    let w = width as usize;
    let h = height as usize;
    let stride = cas_row_stride(w);
    let Some(total_px) = w.checked_mul(h) else {
        return;
    };
    let Some(scratch_needed) = stride.checked_mul(3) else {
        return;
    };
    if w < 3 || h < 3 || words.len() < total_px || cas_rows.len() < scratch_needed {
        return;
    }
    let card_l = card.x as usize;
    let card_t = card.y as usize;
    let card_r = card.x.saturating_add(card.w).min(width) as usize;
    let card_b = card.y.saturating_add(card.h).min(height) as usize;
    if card_r.saturating_sub(card_l) < 3 || card_b.saturating_sub(card_t) < 3 {
        return;
    }
    let gain_q5 = (strength.clamp(0.0, 1.0) * 24.0 + 0.5) as i16;
    if gain_q5 <= 0 {
        return;
    }

    cas_rows[card_l..card_r].copy_from_slice(&words[card_t * w + card_l..card_t * w + card_r]);
    cas_rows[stride + card_l..stride + card_r]
        .copy_from_slice(&words[(card_t + 1) * w + card_l..(card_t + 1) * w + card_r]);
    let mut prev_slot = 0usize;
    let mut curr_slot = 1usize;
    let mut next_slot = 2usize;

    for y in (card_t + 1)..(card_b - 1) {
        let next_src = (y + 1) * w;
        let next_off = next_slot * stride;
        cas_rows[next_off + card_l..next_off + card_r]
            .copy_from_slice(&words[next_src + card_l..next_src + card_r]);
        let prev_off = prev_slot * stride;
        let curr_off = curr_slot * stride;
        let dst_row = y * w;
        for x in (card_l + 1)..(card_r - 1) {
            words[dst_row + x] = cas_word_q5(
                cas_rows[curr_off + x],
                cas_rows[prev_off + x],
                cas_rows[next_off + x],
                cas_rows[curr_off + x - 1],
                cas_rows[curr_off + x + 1],
                gain_q5,
            );
        }
        let old_prev = prev_slot;
        prev_slot = curr_slot;
        curr_slot = next_slot;
        next_slot = old_prev;
    }
}

/// Internal benchmark mode for isolated CPU CAS measurements in `benches/render_benchmark.rs`.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub enum CasBenchBackend {
    Scalar,
    SimdBaseline,
    SimdNative,
}

/// Internal benchmark harness helper to isolate `apply_cas_sharpen` from text shaping/rasterization.
#[doc(hidden)]
pub fn bench_apply_cas_sharpen(
    backend: CasBenchBackend,
    words: &mut [u32],
    cas_rows: &mut [u32],
    width: u32,
    height: u32,
    strength: f32,
) {
    let card = PixelRect {
        x: 4,
        y: 4,
        w: width.saturating_sub(8),
        h: height.saturating_sub(8),
    };
    match backend {
        CasBenchBackend::Scalar => {
            apply_cas_sharpen_scalar(words, cas_rows, width, height, card, strength);
        }
        CasBenchBackend::SimdBaseline => {
            apply_cas_sharpen(Level::baseline(), words, cas_rows, width, height, card, strength);
        }
        CasBenchBackend::SimdNative => {
            apply_cas_sharpen(Level::new(), words, cas_rows, width, height, card, strength);
        }
    }
}

/// Required scratch length (in `u32` words) for `bench_apply_cas_sharpen`.
#[doc(hidden)]
pub const fn bench_cas_scratch_len(width: u32) -> usize {
    cas_row_stride(width as usize) * 3
}

/// Convert `nexa-render-cpu`'s `0x00RRGGBB` word buffer into a transparent rounded-card RGBA8
/// buffer with anti-aliased edges and a subtle glass rim border.
///
/// Hot-path layout optimization:
/// - Rows outside the card vertical span are zero-filled directly.
/// - Interior rows skip SDF evaluation across the entire horizontal interior span (only the
///   1px left/right border and margins are touched separately), keeping the inner swizzle loop
///   branchless and autovectorizable.
/// - Rounded-corner SDF is evaluated only in the top/bottom corner bands (~<2% of pixels).
#[allow(clippy::too_many_arguments)]
fn swizzle_rounded_rgba8(
    words: &[u32],
    out: &mut [u8],
    width: u32,
    height: u32,
    card: PixelRect,
    radius: f32,
    base_opacity: f32,
    premultiplied: bool,
) {
    let w = width as usize;
    let h = height as usize;
    debug_assert_eq!(words.len(), w * h);
    debug_assert_eq!(out.len(), w * h * 4);

    let card_l = card.x as usize;
    let card_t = card.y as usize;
    let card_r = (card.x + card.w).min(width) as usize;
    let card_b = (card.y + card.h).min(height) as usize;
    let base_alpha_f = base_opacity.clamp(0.0, 1.0);
    let base_alpha_u8 = (base_alpha_f * 255.0 + 0.5) as u8;

    let r_ceil = (radius.ceil() as usize + 2).min((card_b - card_t) / 2);
    let interior_top = card_t + r_ceil;
    let interior_bottom = card_b.saturating_sub(r_ceil);

    let cx = card.x as f32 + card.w as f32 * 0.5;
    let cy = card.y as f32 + card.h as f32 * 0.5;
    let half_w = card.w as f32 * 0.5;
    let half_h = card.h as f32 * 0.5;
    let r = radius.min(half_w.min(half_h));

    // Top transparent margin rows.
    if card_t > 0 {
        out[..card_t * w * 4].fill(0);
    }

    for y in card_t..card_b {
        let row_word_off = y * w;
        let row_out_off = row_word_off * 4;

        // Left & right transparent margins on this row.
        if card_l > 0 {
            out[row_out_off..row_out_off + card_l * 4].fill(0);
        }
        if card_r < w {
            out[row_out_off + card_r * 4..row_out_off + w * 4].fill(0);
        }

        let v_t = ((y - card_t) as f32 / (card.h.max(1) as f32)).clamp(0.0, 1.0);
        let border_rgb = lerp_rgb(CARD_BORDER_TOP_RGB, CARD_BORDER_BOTTOM_RGB, v_t);

        let is_interior_row = y >= interior_top && y < interior_bottom;
        if is_interior_row && card_r >= card_l + 6 {
            // 2px smooth left bevel + 2px smooth right bevel, fast branchless interior span.
            write_border_pixel(
                words[row_word_off + card_l],
                border_rgb,
                STRAIGHT_RIM_WEIGHT,
                base_alpha_u8,
                premultiplied,
                &mut out[row_out_off + card_l * 4..row_out_off + (card_l + 1) * 4],
            );
            write_border_pixel(
                words[row_word_off + card_l + 1],
                border_rgb,
                STRAIGHT_RIM_INNER_WEIGHT,
                base_alpha_u8,
                premultiplied,
                &mut out[row_out_off + (card_l + 1) * 4..row_out_off + (card_l + 2) * 4],
            );

            let inner_start = card_l + 2;
            let inner_end = card_r - 2;
            let src_span = &words[row_word_off + inner_start..row_word_off + inner_end];
            let dst_span = &mut out[row_out_off + inner_start * 4..row_out_off + inner_end * 4];
            swizzle_interior_span(src_span, dst_span, base_alpha_u8, premultiplied);

            write_border_pixel(
                words[row_word_off + card_r - 2],
                border_rgb,
                STRAIGHT_RIM_INNER_WEIGHT,
                base_alpha_u8,
                premultiplied,
                &mut out[row_out_off + (card_r - 2) * 4..row_out_off + (card_r - 1) * 4],
            );
            write_border_pixel(
                words[row_word_off + card_r - 1],
                border_rgb,
                STRAIGHT_RIM_WEIGHT,
                base_alpha_u8,
                premultiplied,
                &mut out[row_out_off + (card_r - 1) * 4..row_out_off + card_r * 4],
            );
            continue;
        }

        // Top / bottom rounded corner band:
        // Only the left/right `r_ceil` corner spans need SDF evaluation (`hypot`).
        // The middle span (between left and right corners) on rows strictly inside the
        // 2px vertical border uses the fast branchless interior swizzle!
        let py = y as f32 + 0.5;
        let qy = (py - cy).abs() - (half_h - r);
        let corner_w = r_ceil.min((card_r - card_l) / 2);
        let mid_start = card_l + corner_w;
        let mid_end = card_r - corner_w;
        let in_vertical_border = y < card_t + 2 || y + 2 >= card_b;

        if mid_start < mid_end {
            // Left corner SDF
            swizzle_sdf_span(
                &words[row_word_off..row_word_off + w],
                &mut out[row_out_off..row_out_off + w * 4],
                card_l..mid_start,
                cx,
                half_w,
                r,
                qy,
                border_rgb,
                base_alpha_f,
                premultiplied,
            );
            // Middle straight span (zero SDF / zero hypot): 2 px smooth bevel on top/bottom edges.
            if in_vertical_border && (y == card_t || y + 1 == card_b) {
                for x in mid_start..mid_end {
                    write_border_pixel(
                        words[row_word_off + x],
                        border_rgb,
                        STRAIGHT_RIM_WEIGHT,
                        base_alpha_u8,
                        premultiplied,
                        &mut out[row_out_off + x * 4..row_out_off + (x + 1) * 4],
                    );
                }
            } else if in_vertical_border && (y == card_t + 1 || y + 2 == card_b) {
                for x in mid_start..mid_end {
                    write_border_pixel(
                        words[row_word_off + x],
                        border_rgb,
                        STRAIGHT_RIM_INNER_WEIGHT,
                        base_alpha_u8,
                        premultiplied,
                        &mut out[row_out_off + x * 4..row_out_off + (x + 1) * 4],
                    );
                }
            } else {
                let src_span = &words[row_word_off + mid_start..row_word_off + mid_end];
                let dst_span = &mut out[row_out_off + mid_start * 4..row_out_off + mid_end * 4];
                swizzle_interior_span(src_span, dst_span, base_alpha_u8, premultiplied);
            }
            // Right corner SDF
            swizzle_sdf_span(
                &words[row_word_off..row_word_off + w],
                &mut out[row_out_off..row_out_off + w * 4],
                mid_end..card_r,
                cx,
                half_w,
                r,
                qy,
                border_rgb,
                base_alpha_f,
                premultiplied,
            );
        } else {
            swizzle_sdf_span(
                &words[row_word_off..row_word_off + w],
                &mut out[row_out_off..row_out_off + w * 4],
                card_l..card_r,
                cx,
                half_w,
                r,
                qy,
                border_rgb,
                base_alpha_f,
                premultiplied,
            );
        }
    }

    // Bottom transparent margin rows, plus 1 px edge-color bleed immediately outside the
    // entire card perimeter (straight edges, all 8 rounded-corner tangent junctions, and r=0
    // corners) wherever the adjacent card pixel has alpha > 0, eliminating black bilinear fringe.
    if card_b < h {
        out[card_b * w * 4..].fill(0);
    }
    if !premultiplied {
        if card_t > 0 {
            let dst_row = (card_t - 1) * w * 4;
            let src_row = card_t * w * 4;
            for x in card_l..card_r {
                if out[src_row + x * 4 + 3] > 0 {
                    let off = dst_row + x * 4;
                    out[off..off + 4].copy_from_slice(&[
                        CARD_BORDER_TOP_RGB[0],
                        CARD_BORDER_TOP_RGB[1],
                        CARD_BORDER_TOP_RGB[2],
                        0,
                    ]);
                }
            }
        }
        if card_b < h {
            let dst_row = card_b * w * 4;
            let src_row = (card_b - 1) * w * 4;
            for x in card_l..card_r {
                if out[src_row + x * 4 + 3] > 0 {
                    let off = dst_row + x * 4;
                    out[off..off + 4].copy_from_slice(&[
                        CARD_BORDER_BOTTOM_RGB[0],
                        CARD_BORDER_BOTTOM_RGB[1],
                        CARD_BORDER_BOTTOM_RGB[2],
                        0,
                    ]);
                }
            }
        }
        let inv_h = 1.0 / (card.h.max(1) as f32);
        for y in card_t..card_b {
            let v_t = ((y - card_t) as f32 * inv_h).clamp(0.0, 1.0);
            let rgb = lerp_rgb(CARD_BORDER_TOP_RGB, CARD_BORDER_BOTTOM_RGB, v_t);
            let row_off = y * w * 4;
            if card_l > 0 && out[row_off + card_l * 4 + 3] > 0 {
                let off = row_off + (card_l - 1) * 4;
                out[off..off + 4].copy_from_slice(&[rgb[0], rgb[1], rgb[2], 0]);
            }
            if card_r < w && out[row_off + (card_r - 1) * 4 + 3] > 0 {
                let off = row_off + card_r * 4;
                out[off..off + 4].copy_from_slice(&[rgb[0], rgb[1], rgb[2], 0]);
            }
        }
    }
}

fn set_text_run_if_changed(world: &mut RenderWorld, run: TextRunHandle, next: &str) {
    if world.text_run_content_ref(run).map(|s| s.as_ref()) != Some(next) {
        world.set_text_run(run, Arc::from(next));
    }
}

#[inline]
fn swizzle_interior_span(
    src_span: &[u32],
    dst_span: &mut [u8],
    base_alpha_u8: u8,
    premultiplied: bool,
) {
    if premultiplied {
        let a_u16 = u16::from(base_alpha_u8);
        for (&word, dst) in src_span.iter().zip(dst_span.as_chunks_mut::<4>().0) {
            let r8 = ((word >> 16) & 0xFF) as u16;
            let g8 = ((word >> 8) & 0xFF) as u16;
            let b8 = (word & 0xFF) as u16;
            dst[0] = ((r8 * a_u16 + 127) / 255) as u8;
            dst[1] = ((g8 * a_u16 + 127) / 255) as u8;
            dst[2] = ((b8 * a_u16 + 127) / 255) as u8;
            dst[3] = base_alpha_u8;
        }
    } else {
        for (&word, dst) in src_span.iter().zip(dst_span.as_chunks_mut::<4>().0) {
            dst[0] = ((word >> 16) & 0xFF) as u8;
            dst[1] = ((word >> 8) & 0xFF) as u8;
            dst[2] = (word & 0xFF) as u8;
            dst[3] = base_alpha_u8;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn swizzle_sdf_span(
    row_words: &[u32],
    row_out: &mut [u8],
    xs: std::ops::Range<usize>,
    cx: f32,
    half_w: f32,
    r: f32,
    qy_row_center: f32,
    border_rgb: [u8; 3],
    base_alpha_f: f32,
    premultiplied: bool,
) {
    const SUB: [f32; 4] = [-0.375, -0.125, 0.125, 0.375];
    let hw_r = half_w - r;
    let br = f32::from(border_rgb[0]);
    let bg = f32::from(border_rgb[1]);
    let bb = f32::from(border_rgb[2]);
    let cy_offset_hint = qy_row_center;

    for x in xs {
        let px = x as f32 + 0.5;
        let qx = (px - cx).abs() - hw_r;
        let qx_p = qx.max(0.0);
        let qy_p = cy_offset_hint.max(0.0);
        let outside_c = (qx_p * qx_p + qy_p * qy_p).sqrt() + qx.max(cy_offset_hint).min(0.0) - r;

        let dst = &mut row_out[x * 4..(x + 1) * 4];
        if outside_c >= 0.85 {
            if !premultiplied && outside_c < 2.35 {
                // Bleed nearest border RGB with alpha=0 so SteamVR bilinear sampling never pulls
                // black [0,0,0] fringes into straight-alpha rounded corners.
                dst[0] = border_rgb[0];
                dst[1] = border_rgb[1];
                dst[2] = border_rgb[2];
                dst[3] = 0;
            } else {
                dst.fill(0);
            }
            continue;
        }

        let word = row_words[x];
        let src_r = ((word >> 16) & 0xFF) as f32;
        let src_g = ((word >> 8) & 0xFF) as f32;
        let src_b = (word & 0xFF) as f32;

        // Fast path for fully interior pixels well away from the 2.1 px rim & outer arc.
        if outside_c <= -2.65 {
            let a8 = (base_alpha_f * 255.0 + 0.5) as u8;
            if premultiplied {
                dst[0] = (src_r * base_alpha_f + 0.5).clamp(0.0, 255.0) as u8;
                dst[1] = (src_g * base_alpha_f + 0.5).clamp(0.0, 255.0) as u8;
                dst[2] = (src_b * base_alpha_f + 0.5).clamp(0.0, 255.0) as u8;
            } else {
                dst[0] = src_r as u8;
                dst[1] = src_g as u8;
                dst[2] = src_b as u8;
            }
            dst[3] = a8;
            continue;
        }

        // 4x4 stratified subpixel supersampling across the rounded-corner arc and glass rim
        // eliminates single-sample stair-stepping on blue-tinted corners.
        let mut cov_sum = 0.0_f32;
        let mut rim_sum = 0.0_f32;
        for &sy in &SUB {
            let qy_s = cy_offset_hint + sy;
            let qy_sp = qy_s.max(0.0);
            let qy_sp2 = qy_sp * qy_sp;
            for &sx in &SUB {
                let qx_s = (px + sx - cx).abs() - hw_r;
                let qx_sp = qx_s.max(0.0);
                let o = (qx_sp * qx_sp + qy_sp2).sqrt() + qx_s.max(qy_s).min(0.0) - r;
                if o < 0.0 {
                    cov_sum += 1.0;
                    rim_sum += sdf_rim_weight(o);
                }
            }
        }
        if cov_sum == 0.0 {
            if !premultiplied {
                dst[0] = border_rgb[0];
                dst[1] = border_rgb[1];
                dst[2] = border_rgb[2];
                dst[3] = 0;
            } else {
                dst.fill(0);
            }
            continue;
        }
        let cov = cov_sum * (1.0 / 16.0);
        let rim = (rim_sum / cov_sum).clamp(0.0, 1.0);
        let r8 = src_r * (1.0 - rim) + br * rim;
        let g8 = src_g * (1.0 - rim) + bg * rim;
        let b8 = src_b * (1.0 - rim) + bb * rim;

        let alpha_f = cov * base_alpha_f;
        let a8 = (alpha_f * 255.0 + 0.5) as u8;
        if premultiplied {
            dst[0] = ((r8 * alpha_f + 0.5).clamp(0.0, 255.0) as u8).min(a8);
            dst[1] = ((g8 * alpha_f + 0.5).clamp(0.0, 255.0) as u8).min(a8);
            dst[2] = ((b8 * alpha_f + 0.5).clamp(0.0, 255.0) as u8).min(a8);
        } else {
            dst[0] = (r8 + 0.5).clamp(0.0, 255.0) as u8;
            dst[1] = (g8 + 0.5).clamp(0.0, 255.0) as u8;
            dst[2] = (b8 + 0.5).clamp(0.0, 255.0) as u8;
        }
        dst[3] = a8;
    }
}

#[inline(always)]
fn lerp_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    [
        (f32::from(a[0]) + (f32::from(b[0]) - f32::from(a[0])) * t + 0.5) as u8,
        (f32::from(a[1]) + (f32::from(b[1]) - f32::from(a[1])) * t + 0.5) as u8,
        (f32::from(a[2]) + (f32::from(b[2]) - f32::from(a[2])) * t + 0.5) as u8,
    ]
}

#[inline(always)]
fn write_border_pixel(
    word: u32,
    border: [u8; 3],
    weight: f32,
    alpha: u8,
    premultiplied: bool,
    dst: &mut [u8],
) {
    let r = (((word >> 16) & 0xFF) as f32) * (1.0 - weight) + f32::from(border[0]) * weight;
    let g = (((word >> 8) & 0xFF) as f32) * (1.0 - weight) + f32::from(border[1]) * weight;
    let b = ((word & 0xFF) as f32) * (1.0 - weight) + f32::from(border[2]) * weight;
    if premultiplied {
        let af = f32::from(alpha) / 255.0;
        dst[0] = (r * af + 0.5).clamp(0.0, 255.0) as u8;
        dst[1] = (g * af + 0.5).clamp(0.0, 255.0) as u8;
        dst[2] = (b * af + 0.5).clamp(0.0, 255.0) as u8;
    } else {
        dst[0] = (r + 0.5).clamp(0.0, 255.0) as u8;
        dst[1] = (g + 0.5).clamp(0.0, 255.0) as u8;
        dst[2] = (b + 0.5).clamp(0.0, 255.0) as u8;
    }
    dst[3] = alpha;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification::NotificationId;

    #[test]
    fn renders_default_transparent_rounded_card_with_exact_payload() {
        let cfg = OverlayConfig::default();
        let mut renderer = EmbeddedNotificationRenderer::new(&cfg);
        let n = Notification {
            id: NotificationId(1),
            app_id: "com.discord".into(),
            app_name: "Discord".into(),
            title: "Alex".into(),
            body: "Are you joining us in VR tonight?".into(),
            created_at: SystemTime::now(),
            icon_key: None,
        };

        let bytes = renderer.render_notification(&n, None, SystemTime::now());
        let expected_len = (cfg.width_px as usize) * (cfg.height_px as usize) * 4;
        assert_eq!(bytes.len(), expected_len);

        // Outer corner (0, 0) must be completely transparent [0, 0, 0, 0].
        assert_eq!(&bytes[0..4], &[0, 0, 0, 0]);
        // Rounded card corner clip pixel at (4, 4) must also be fully transparent.
        let corner_off = (4 * cfg.width_px as usize + 4) * 4;
        assert_eq!(bytes[corner_off + 3], 0);
        // Center pixel must be visible with base opacity (~245 for 0.96).
        let center_off = ((cfg.height_px as usize / 2) * cfg.width_px as usize
            + (cfg.width_px as usize / 2))
            * 4;
        assert!(bytes[center_off + 3] >= 240);
    }

    #[test]
    fn cas_sharpen_boosts_edge_contrast_without_ringing_overshoot() {
        let level = Level::new();
        // 16x5 bright-side ramp exercising BOTH the 8-pixel AVX2 SIMD loop and scalar tail.
        let w = 16u32;
        let h = 5u32;
        let mut bright_words = vec![0x00141414u32; (w * h) as usize];
        for y in 0..5 {
            for x in 0..16 {
                let off = y * 16 + x;
                if x == 2 || x == 10 {
                    bright_words[off] = 0x00A0A0A0; // 160 bright-side AA edge
                } else if (3..=6).contains(&x) || x >= 11 {
                    bright_words[off] = 0x00FFFFFF; // 255 pure white glyph interior
                }
            }
        }
        let mut scratch = vec![0u32; cas_row_stride(w as usize) * 3];
        let original = bright_words.clone();

        // 0.0 and NaN must be exact bit-identical no-ops.
        apply_cas_sharpen(level, &mut bright_words, &mut scratch, w, h, PixelRect { x: 0, y: 0, w, h }, 0.0);
        assert_eq!(bright_words, original);
        apply_cas_sharpen(level, &mut bright_words, &mut scratch, w, h, PixelRect { x: 0, y: 0, w, h }, f32::NAN);
        assert_eq!(bright_words, original);

        // Verify exact 32-bit parity across AVX2/native SIMD, baseline SIMD, and pure scalar oracle.
        let mut baseline_words = original.clone();
        let mut scalar_words = original.clone();
        apply_cas_sharpen(level, &mut bright_words, &mut scratch, w, h, PixelRect { x: 0, y: 0, w, h }, 0.5);
        apply_cas_sharpen(Level::baseline(), &mut baseline_words, &mut scratch, w, h, PixelRect { x: 0, y: 0, w, h }, 0.5);
        apply_cas_sharpen_scalar(&mut scalar_words, &mut scratch, w, h, PixelRect { x: 0, y: 0, w, h }, 0.5);
        assert_eq!(bright_words, scalar_words, "native SIMD vs scalar oracle mismatch");
        assert_eq!(baseline_words, scalar_words, "baseline SIMD vs scalar oracle mismatch");

        // Bright-side edges in BOTH SIMD lane (x=2) and scalar tail (x=10) boost evenly across RGB.
        for edge_x in [2usize, 10] {
            let px = bright_words[2 * 16 + edge_x];
            let r = ((px >> 16) & 0xFF) as u8;
            let b = (px & 0xFF) as u8;
            assert!(r > 160, "expected bright edge boost at x={edge_x}, got {r}");
            assert_eq!(r, b, "all RGB channels must sharpen evenly on pure white text");
        }
        // Solid interior (255) and flat background (20) never ring or overshoot.
        assert_eq!((bright_words[2 * 16 + 4] & 0xFF) as u8, 255);
        assert_eq!((bright_words[2 * 16 + 1] & 0xFF) as u8, 20);

        // Dark-side transition edge (80 between 20 and 255) must move strictly DOWN without undershoot
        // and match scalar oracle across the entire buffer.
        let mut dark_words = vec![0x00141414u32; (w * h) as usize];
        for y in 0..5 {
            dark_words[y * 16 + 2] = 0x00505050; // 80 dark-side AA edge (inside SIMD chunk)
            for x in 3..16 {
                dark_words[y * 16 + x] = 0x00FFFFFF;
            }
        }
        let mut dark_scalar = dark_words.clone();
        apply_cas_sharpen(level, &mut dark_words, &mut scratch, w, h, PixelRect { x: 0, y: 0, w, h }, 0.5);
        apply_cas_sharpen_scalar(&mut dark_scalar, &mut scratch, w, h, PixelRect { x: 0, y: 0, w, h }, 0.5);
        assert_eq!(dark_words, dark_scalar, "dark ramp SIMD vs scalar mismatch");
        let dark_val = (dark_words[2 * 16 + 2] & 0xFF) as u8;
        assert!(
            (20..80).contains(&dark_val),
            "expected dark edge pull without undershoot, got {dark_val}"
        );

        // Full render_notification with CAS enabled preserves transparent corners [0, 0, 0, 0].
        let cfg_cas = OverlayConfig {
            sharpen_strength: 0.5,
            ..Default::default()
        };
        let mut r_cas = EmbeddedNotificationRenderer::new(&cfg_cas);
        let n = Notification {
            id: NotificationId(1),
            app_id: "discord".into(),
            app_name: "Discord".into(),
            title: "Alex".into(),
            body: "CAS alpha preservation check".into(),
            created_at: SystemTime::now(),
            icon_key: None,
        };
        let rgba = r_cas.render_notification(&n, None, SystemTime::now());
        assert_eq!(&rgba[0..4], &[0, 0, 0, 0]);
        let corner_off = (4 * cfg_cas.width_px as usize + 4) * 4;
        assert_eq!(rgba[corner_off + 3], 0);
    }

    #[test]
    fn cas_simd_exact_parity_all_distinct_asymmetric_rgb_and_degenerate_rects() {
        // 19x7 all-distinct asymmetric-RGB + mixed 0x00/0xFF high-byte buffer with odd card offset
        // (x=1, y=1, w=17, h=5 -> x_start=2, x_end=17: 8 distinct SIMD lanes spanning both 128-bit
        // AVX2 halves + 7 scalar tail pixels) at both strength=1.0 (gain_q5=24 peak i16) and 0.35.
        let w = 19u32;
        let h = 7u32;
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut initial = Vec::with_capacity((w * h) as usize);
        for i in 0..(w * h) {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let r = ((seed >> 16) & 0xFF) as u32;
            let g = ((seed >> 24) & 0xFF) as u32;
            let b = ((seed >> 32) & 0xFF) as u32;
            // Mix 0x00 (panel) and 0xFF (text/icon) upper bytes plus explicit 0/255 extremes.
            let hi = if (i & 1) == 0 { 0x00 } else { 0xFF };
            let px = match i % 11 {
                0 => (hi << 24) | 0x00FF_00FF,
                1 => (hi << 24) | 0x0000_FF00,
                _ => (hi << 24) | (r << 16) | (g << 8) | b,
            };
            initial.push(px);
        }

        let card = PixelRect { x: 1, y: 1, w: 17, h: 5 };
        let mut scratch = vec![0u32; cas_row_stride(w as usize) * 3];

        for strength in [0.35f32, 1.0f32] {
            let mut native = initial.clone();
            let mut baseline = initial.clone();
            let mut scalar = initial.clone();
            apply_cas_sharpen(Level::new(), &mut native, &mut scratch, w, h, card, strength);
            apply_cas_sharpen(Level::baseline(), &mut baseline, &mut scratch, w, h, card, strength);
            apply_cas_sharpen_scalar(&mut scalar, &mut scratch, w, h, card, strength);

            assert_eq!(
                native, scalar,
                "native SIMD vs scalar oracle mismatch at strength={strength}"
            );
            assert_eq!(
                baseline, scalar,
                "baseline SIMD vs scalar oracle mismatch at strength={strength}"
            );
            // Outer margin outside `card` must remain completely untouched.
            assert_eq!(&native[0..w as usize], &initial[0..w as usize]);
        }

        // Degenerate rects and undersized scratch must be safe no-ops without panicking.
        let mut deg = initial.clone();
        for bad_card in [
            PixelRect { x: w, y: 0, w: 10, h: 5 },
            PixelRect { x: w + 5, y: 0, w: 10, h: 5 },
            PixelRect { x: 0, y: 0, w: 2, h: 5 },
            PixelRect { x: 0, y: 0, w: 10, h: 2 },
        ] {
            apply_cas_sharpen(Level::new(), &mut deg, &mut scratch, w, h, bad_card, 1.0);
            assert_eq!(deg, initial);
        }
        let mut tiny_scratch = vec![0u32; 4];
        apply_cas_sharpen(Level::new(), &mut deg, &mut tiny_scratch, w, h, card, 1.0);
        assert_eq!(deg, initial);
        let mut tiny_buf = vec![0x0012_3456u32; 4];
        let tiny_orig = tiny_buf.clone();
        apply_cas_sharpen(Level::new(), &mut tiny_buf, &mut scratch, 2, 2, PixelRect { x: 0, y: 0, w: 2, h: 2 }, 1.0);
        assert_eq!(tiny_buf, tiny_orig);
    }

    #[test]
    fn reconfigure_preserves_hmd_matched_dimensions_until_disabled() {
        let mut cfg = OverlayConfig::default();
        let mut renderer = EmbeddedNotificationRenderer::new_for_hmd(648, 204, &cfg);
        assert_eq!(renderer.dimensions(), (648, 204));

        cfg.sharpen_strength = 0.5;
        cfg.opacity = 0.9;
        renderer.reconfigure(&cfg);
        assert_eq!(renderer.dimensions(), (648, 204));

        cfg.auto_match_hmd_ppd = false;
        renderer.reconfigure(&cfg);
        assert_eq!(renderer.dimensions(), (cfg.width_px, cfg.height_px));
    }

    #[test]
    fn full_bleed_square_icon_corners_stay_concentric_inside_icon_box() {
        // Bright red opaque 128x128 square icon constructed directly via `from_rgba8`
        // (occupying 100% of its pixels) must NOT bleed into `icon_box`'s rounded corners.
        let cfg = OverlayConfig {
            sharpen_strength: 0.0,
            ..Default::default()
        };
        let mut renderer = EmbeddedNotificationRenderer::new(&cfg);
        let n = Notification {
            id: NotificationId(9),
            app_id: "com.test.fullbleed".into(),
            app_name: "SquareApp".into(),
            title: "Corner Fit".into(),
            body: "Full-bleed icon corners must stay inside the rounded icon frame.".into(),
            created_at: SystemTime::now(),
            icon_key: None,
        };
        let mut red_rgba = vec![0u8; 128 * 128 * 4];
        for px in red_rgba.as_chunks_mut::<4>().0 {
            *px = [250, 20, 20, 255];
        }
        let icon = AppIcon::from_rgba8(128, 128, &red_rgba, 1).expect("icon");
        let img_rect = renderer.layout.icon_image;
        let rgba = renderer.render_notification(&n, Some(&icon), SystemTime::now());
        let w = cfg.width_px as usize;

        // All 4 corners of `icon_image` lie outside the concentric rounded corner arc, so each
        // must show the dark slate card/icon_box background (low red), NOT bright red (250).
        let corners = [
            ("TL", img_rect.x, img_rect.y),
            ("TR", img_rect.x + img_rect.w - 1, img_rect.y),
            ("BL", img_rect.x, img_rect.y + img_rect.h - 1),
            ("BR", img_rect.x + img_rect.w - 1, img_rect.y + img_rect.h - 1),
        ];
        for (label, cx, cy) in corners {
            let off = (cy as usize * w + cx as usize) * 4;
            assert!(
                rgba[off] < 90,
                "full-bleed icon {label} corner leaked outside rounded frame: rgb=({},{},{})",
                rgba[off],
                rgba[off + 1],
                rgba[off + 2]
            );
        }
        // All 4 straight-edge midpoints and center must display the bright red icon cleanly
        // (proving we did not over-clip straight edges).
        let mid_x = img_rect.x + img_rect.w / 2;
        let mid_y = img_rect.y + img_rect.h / 2;
        for (label, px, py) in [
            ("top-mid", mid_x, img_rect.y + 1),
            ("bot-mid", mid_x, img_rect.y + img_rect.h - 2),
            ("left-mid", img_rect.x + 1, mid_y),
            ("right-mid", img_rect.x + img_rect.w - 2, mid_y),
            ("center", mid_x, mid_y),
        ] {
            let off = (py as usize * w + px as usize) * 4;
            assert!(
                rgba[off] > 220 && rgba[off + 1] < 50,
                "icon {label} color unexpected: rgb=({},{},{})",
                rgba[off],
                rgba[off + 1],
                rgba[off + 2]
            );
        }
        // Uploading to `TexturePixelMirror` must share the exact `Arc<Vec<u8>>` zero-copy.
        assert_eq!(
            Arc::strong_count(&icon.bgra),
            2,
            "TexturePixelMirror must adopt icon.bgra zero-copy without cloning"
        );
    }

    #[test]
    fn card_vertical_rim_matches_sdf_corner_band_seamlessly() {
        let w = 256u32;
        let h = 128u32;
        let card = PixelRect { x: 4, y: 4, w: 248, h: 120 };
        let radius = 20.0f32;
        let r_ceil = (radius.ceil() as usize + 2).min((card.h as usize) / 2);
        let interior_top = card.y as usize + r_ceil;
        let words = vec![0x0010_2030u32; (w * h) as usize];
        let mut out = vec![0u8; (w * h * 4) as usize];

        for premul in [false, true] {
            swizzle_rounded_rgba8(&words, &mut out, w, h, card, radius, 0.96, premul);
            // Vertical corner-to-straight seams (both outer & inner bevel columns).
            for border_x in [
                card.x as usize,
                card.x as usize + 1,
                (card.x + card.w - 2) as usize,
                (card.x + card.w - 1) as usize,
            ] {
                let sdf_off = ((interior_top - 1) * w as usize + border_x) * 4;
                let str_off = (interior_top * w as usize + border_x) * 4;
                for c in 0..4 {
                    let diff = out[sdf_off + c].abs_diff(out[str_off + c]);
                    assert!(
                        diff <= 1,
                        "vertical rim seam at x={border_x} ch={c} (premul={premul}): sdf={} straight={}",
                        out[sdf_off + c],
                        out[str_off + c]
                    );
                }
            }
            // Horizontal corner-to-straight seams (both outer & inner bevel rows).
            let mid_start = card.x as usize + r_ceil;
            let mid_end = (card.x + card.w) as usize - r_ceil;
            for border_y in [
                card.y as usize,
                card.y as usize + 1,
                (card.y + card.h - 2) as usize,
                (card.y + card.h - 1) as usize,
            ] {
                for (sdf_x, str_x) in [(mid_start - 1, mid_start), (mid_end, mid_end - 1)] {
                    let sdf_off = (border_y * w as usize + sdf_x) * 4;
                    let str_off = (border_y * w as usize + str_x) * 4;
                    for c in 0..4 {
                        let diff = out[sdf_off + c].abs_diff(out[str_off + c]);
                        assert!(
                            diff <= 1,
                            "horizontal rim seam at y={border_y} x={sdf_x}/{str_x} ch={c} (premul={premul}): sdf={} straight={}",
                            out[sdf_off + c],
                            out[str_off + c]
                        );
                    }
                }
            }
        }
    }
}
