//! nexa-render-core — the backend-neutral **semantic** render ABI for NexaEngine.
//!
//! Design Contract v4.2 firewall (both directions, non-negotiable):
//! - This crate contains **no** `wgpu`, `ash`, `vk`, `openxr`, or softbuffer types.
//!   It describes *what Nexa wants rendered*, never *how a backend renders it*.
//! - SceneSystem never depends on this crate's GPU concepts; renderers never reach
//!   back into `Scene`/`CoreComponents`/ECS storage. The only seam is
//!   `RenderDelta` flowing into [`RenderWorld`]/[`ObjectTable`] mirrors.
//!
//! Slot-stability policy: object tables use free-list/tombstone recycling with
//! generational indices. Swap-remove is forbidden for slots referenced by
//! in-flight frames or pending deltas; stale generations are rejected, never
//! silently aliased.

// deny (not forbid): the SurfaceBinding ABI boundary below requires a small,
// audited unsafe surface (Send/Sync impls + raw-window-handle borrow_raw
// wrappers, each with its own SAFETY documentation). Everything else in this
// crate remains unsafe-free by policy; new unsafe code outside that module
// is still a hard error.
#![deny(unsafe_code)]

pub mod surface;

pub mod world;
pub use surface::SurfaceBinding;
pub use world::*;
// R4A-P2: YUV color metadata moved verbatim from the engine's `rect::types`;
// explicit re-export keeps the two names at the crate root beside `DamageRect`.
pub use world::{ColorMatrix, Nv12FilterHint, YuvRange};

// ---------------------------------------------------------------------------
// Generational handles
// ---------------------------------------------------------------------------

macro_rules! generational_handle {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub struct $name {
            /// Slot index in the owning table. Stable for the slot's lifetime.
            pub index: u32,
            /// Bumped on every recycle; stale handles are rejected by tables.
            pub generation: u32,
        }
    };
}

generational_handle! {
    /// A render-space node slot (spatial record owner). Instance tables
    /// reference nodes; one node may hold a panel, an image, and/or text.
    RenderNodeId
}
generational_handle! {
    /// Geometry record slot (mesh/quad topology source).
    MeshHandle
}
generational_handle! {
    /// Material/shader-parameter-set slot.
    MaterialHandle
}
generational_handle! {
    /// Texture/image resource slot.
    TextureHandle
}

// ---------------------------------------------------------------------------
// Primitives
// ---------------------------------------------------------------------------

/// Physical target size in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
}

/// Axis-aligned bounds in render-space pixels.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Bounds {
    pub min_x: f32,
    pub min_y: f32,
    pub max_x: f32,
    pub max_y: f32,
}

/// Damaged screen region (dirty rect), scene-owned; backends only consume it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DamageRect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl DamageRect {
    pub const fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn intersects(&self, other: &Self) -> bool {
        self.w != 0 && self.h != 0 && other.w != 0 && other.h != 0
            && (self.x as i64) < other.x as i64 + other.w as i64
            && (self.y as i64) < other.y as i64 + other.h as i64
            && (other.x as i64) < self.x as i64 + self.w as i64
            && (other.y as i64) < self.y as i64 + self.h as i64
    }

    /// Partition clipped surface damage into disjoint pieces in caller-owned
    /// storage. `None` means use an exact streaming fallback, never the partial
    /// prefix. An empty result here means no visible pixels, not full redraw.
    pub fn partition(
        damage: &[Self], width: u32, height: u32, pieces: &mut [Self],
    ) -> Option<usize> {
        if damage.len() > pieces.len() || width > i32::MAX as u32 || height > i32::MAX as u32 {
            return None;
        }
        let mut used = 0;
        for &rect in damage {
            let l = rect.x.max(0);
            let t = rect.y.max(0);
            let r = rect.x.saturating_add_unsigned(rect.w).min(width as i32);
            let b = rect.y.saturating_add_unsigned(rect.h).min(height as i32);
            if l >= r || t >= b {
                continue;
            }
            let prefix = used;
            *pieces.get_mut(used)? = Self::new(l, t, (r - l) as u32, (b - t) as u32);
            used += 1;
            // Subtract each accepted piece from the pending suffix. Each
            // subtraction leaves at most four mutually disjoint strips.
            for i in 0..prefix {
                let cut = pieces[i];
                let mut j = prefix;
                let mut stop = used;
                while j < stop {
                    let p = pieces[j];
                    if !p.intersects(&cut) {
                        j += 1;
                        continue;
                    }
                    stop -= 1;
                    used -= 1;
                    pieces[j] = pieces[stop];
                    pieces[stop] = pieces[used];
                    let right = p.x + p.w as i32;
                    let bottom = p.y + p.h as i32;
                    let y0 = p.y.max(cut.y);
                    let y1 = bottom.min(cut.y + cut.h as i32);
                    for (x, y, end, last) in [
                        (p.x, p.y, right, y0),
                        (p.x, y1, right, bottom),
                        (p.x, y0, cut.x, y1),
                        (cut.x + cut.w as i32, y0, right, y1),
                    ] {
                        if x < end && y < last {
                            *pieces.get_mut(used)? = Self::new(x, y, (end - x) as u32, (last - y) as u32);
                            used += 1;
                        }
                    }
                }
                if used == prefix {
                    break;
                }
            }
            // Rejoin adjacent equal-height strips after subtraction. This
            // keeps shifted pairs at one copy/span instead of two per row.
            let mut j = prefix;
            while j < used {
                let p = pieces[j];
                if let Some(prev) = pieces[..prefix].iter_mut().find(|r| {
                    r.y == p.y && r.h == p.h &&
                        (r.x + r.w as i32 == p.x || p.x + p.w as i32 == r.x)
                }) {
                    prev.x = prev.x.min(p.x);
                    prev.w += p.w;
                    used -= 1;
                    pieces[j] = pieces[used];
                } else {
                    j += 1;
                }
            }
        }
        Some(used)
    }

    /// Exact fallback for an exhausted partition. `bounds` must already be
    /// clipped to the nonnegative surface. Each 2048-column tile has at most
    /// 1024 runs. Carry identical runs across y events instead of splitting
    /// unrelated strips at every event in the tile.
    #[inline(never)]
    pub fn stream_union(damage: &[Self], bounds: Self, mut emit: impl FnMut(Self)) {
        let right = bounds.x.saturating_add_unsigned(bounds.w);
        let bottom = bounds.y.saturating_add_unsigned(bounds.h);
        let mut base = bounds.x;
        while base < right {
            let end = right.min(base.saturating_add(2048));
            let mut previous = [(0u16, 0u16, 0i32); 1024];
            let mut current = previous;
            let mut n = 0;
            let mut top = bounds.y;
            while top < bottom {
                let mut next = bottom;
                let mut words = [0u64; 32];
                for dr in damage {
                    let mut x = dr.x.max(base);
                    let limit = dr.x.saturating_add_unsigned(dr.w).min(end);
                    let last = dr.y.saturating_add_unsigned(dr.h);
                    if x >= limit || last <= top || dr.h == 0 {
                        continue;
                    }
                    if dr.y > top {
                        next = next.min(dr.y);
                        continue;
                    }
                    next = next.min(last);
                    while x < limit {
                        let bit = (x - base) as usize;
                        let len = (64 - bit % 64).min((limit - x) as usize);
                        words[bit / 64] |= (u64::MAX >> (64 - len)) << (bit % 64);
                        x += len as i32;
                    }
                }
                let mut m = 0;
                for (i, mut mask) in words.into_iter().enumerate() {
                    while mask != 0 {
                        let a = mask.trailing_zeros();
                        let b = a + (mask >> a).trailing_ones();
                        let start = (i * 64) as u16 + a as u16;
                        let stop = (i * 64) as u16 + b as u16;
                        if m > 0 && current[m - 1].1 == start {
                            current[m - 1].1 = stop;
                        } else {
                            current[m] = (start, stop, top);
                            m += 1;
                        }
                        mask &= u64::MAX.checked_shl(b).unwrap_or(0);
                    }
                }
                let mut j = 0;
                for &(a, b, y) in &previous[..n] {
                    while j < m && current[j].0 < a {
                        j += 1;
                    }
                    if j < m && current[j].0 == a && current[j].1 == b {
                        current[j].2 = y;
                    } else {
                        emit(Self::new(base + i32::from(a), y, u32::from(b - a), (top - y) as u32));
                    }
                }
                previous[..m].copy_from_slice(&current[..m]);
                n = m;
                top = next;
            }
            for &(a, b, y) in &previous[..n] {
                emit(Self::new(base + i32::from(a), y, u32::from(b - a), (bottom - y) as u32));
            }
            base = end;
        }
    }

    /// Merge two rects into one that contains both
    pub fn merge(&self, other: &Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = (self.x + self.w as i32).max(other.x + other.w as i32);
        let bottom = (self.y + self.h as i32).max(other.y + other.h as i32);

        Self {
            x,
            y,
            w: (right - x) as u32,
            h: (bottom - y) as u32,
        }
    }
}

#[test]
fn damage_partition_matches_pixel_union_and_signals_overflow() {
    let mut pieces = [DamageRect::new(0, 0, 0, 0); 256];
    let mut seed = 1u32;
    let mut next = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        seed >> 28
    };
    for _ in 0..128 {
        let input: [DamageRect; 24] = std::array::from_fn(|_| {
            DamageRect::new(next() as i32 - 3, next() as i32 - 3, next(), next())
        });
        let n = DamageRect::partition(&input, 16, 16, &mut pieces).unwrap();
        let mut streamed = Vec::new();
        DamageRect::stream_union(&input, DamageRect::new(0, 0, 16, 16), |r| streamed.push(r));
        for y in 0..16 {
            for x in 0..16 {
                let pixel = DamageRect::new(x, y, 1, 1);
                assert_eq!(streamed.iter().filter(|p| p.intersects(&pixel)).count(),
                    usize::from(input.iter().any(|r| r.intersects(&pixel))));
                assert_eq!(pieces[..n].iter().filter(|p| p.intersects(&pixel)).count(),
                    usize::from(input.iter().any(|r| r.intersects(&pixel))));
            }
        }
    }
    let cross = [DamageRect::new(2, 0, 1, 5), DamageRect::new(0, 2, 5, 1)];
    assert_eq!(DamageRect::partition(&cross, 5, 5, &mut pieces[..2]), None);
}

/// 2D affine transform: `[a, b, c, d, tx, ty]` mapping local → world space.
///
/// Z-order is spawn order (slot index); no z field exists by design.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transform2D(pub [f32; 6]);

impl Default for Transform2D {
    fn default() -> Self {
        Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0])
    }
}

/// Object capability flags. Bit values are ABI-frozen; additions append new bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RenderFlags(pub u32);

impl RenderFlags {
    pub const VISIBLE: Self = Self(1 << 0);
    pub const OPAQUE: Self = Self(1 << 1);
    pub const NO_HIT_TEST: Self = Self(1 << 2);
    pub const TEXT: Self = Self(1 << 3);

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// Pixel formats the neutral layer can describe. Backends map these natively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureFormat {
    Bgra8UnormSrgb,
    Bgra8Unorm,
    Rgba8Unorm,
    R8Unorm,
    /// Semi-planar 4:2:0 video surface (NV12).
    Nv12,
}

// ---------------------------------------------------------------------------
// Render primitives (R2.5: render-complete neutral records)
// ---------------------------------------------------------------------------

/// Visual interaction state driving panel brightness/glow styling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisualState {
    Unfocused,
    Hovered,
    Pressed,
    Disabled,
}

/// Vertical-gradient rounded-panel style. Colors are linear 0..1 RGBA;
/// `state` selects brightness/glow styling exactly as legacy ButtonState did.
///
/// R4C-A2-ii pass-2 (user ruling 2026-09-05, Row 7 APPROVE): border
/// carriers with VISUAL-SEMANTIC names — the upper edge stroke(s) and the
/// lower elevation stroke. `None` = no stroke (legacy-neutral parity for
/// borderless panels). Backends that cannot stroke a rounded rect
/// legitimately may approximate, but the semantic is carried.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanelStyle {
    /// Corner radius in pixels. Values below `0.0` select hard-edged legacy
    /// `fill_rect` rendering; values at or above `0.0` preserve the current
    /// anti-aliased rounded-panel behavior.
    pub radius: f32,
    pub top_color: [f32; 4],
    pub bottom_color: [f32; 4],
    pub state: VisualState,
    /// Upper-edge stroke color (linear 0..1 RGBA); `None` draws no stroke.
    pub border_top_sides: Option<[f32; 4]>,
    /// Lower-edge (elevation) stroke color; `None` draws no stroke.
    pub border_bottom: Option<[f32; 4]>,
}

impl PanelStyle {
    /// State scales linear RGB, never opacity.
    pub const fn brightness(&self) -> f32 {
        match self.state {
            VisualState::Unfocused => 1.0,
            VisualState::Hovered => 1.1,
            VisualState::Pressed => 0.85,
            VisualState::Disabled => 0.5,
        }
    }

    /// Sentinel radius selecting hard-edged legacy `fill_rect` rendering.
    pub const HARD_EDGE_RADIUS: f32 = -1.0;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

/// Instance-scoped image resampling policy (R4C-A2-ii pass-2, user ruling
/// 2026-09-05 Row 3 APPROVE-with-revision). `minify` applies when the
/// target extent is smaller than the source, `magnify` when larger;
/// equal-size rendering uses [`ResizeFilter::Hardware`] semantics (a
/// direct draw, no derived resize).
///
/// This is a BACKEND-NEUTRAL semantic carried on
/// [`crate::ImageInstance`] — NOT texture metadata: the same source
/// texture may legitimately appear in multiple instances at different
/// scales with different policies in one frame. Backends map it onto
/// their own nearest/bilinear sampler and derived-resize machinery; the
/// wgpu backend maps named kernels onto its existing `ResizeMode`/resize
/// pipeline with a derived-resize cache keyed on (texture, source revision,
/// target extent, policy).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImageResampling {
    pub minify: ResizeFilter,
    pub magnify: ResizeFilter,
}

/// Backend-neutral resize filter selection. `Hardware`/`Nearest` are sampler
/// modes and need no derived resize pass; the named kernels request that
/// class of derived resize when the target extent differs from the source.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ResizeFilter {
    /// Sampler filtering only (bilinear-class); no derived resize pass.
    Hardware,
    /// Nearest-neighbor sampler filtering; no derived resize pass.
    Nearest,
    /// Mitchell-Netravali reconstruction.
    Mitchell,
    /// Lanczos3-class reconstruction (high-quality downscale default).
    Lanczos3,
    /// Lanczos3 with anti-ringing clamp.
    Lanczos3Ar,
    /// EWA Jinc3 with anti-ringing clamp.
    EwaJinc3Ar,
    /// EWA Jinc3 without anti-ringing clamp.
    EwaJinc3,
    /// M-Jinc3 anisotropic downscaling.
    MJinc3,
    /// Edge-adaptive spatial downscaling.
    Easd,
    /// Edge-adaptive spatial upscaling.
    Easu,
    /// Edge-adaptive spatial upsample with contrast-adaptive sharpening;
    /// `sharpness` in 0.0..=1.0 (0.5 = the legacy viewer sweet spot).
    EasuSharpened { sharpness: f32 },
}

impl Default for ImageResampling {
    fn default() -> Self {
        // Hardware on both axes: the pre-R4C-A2-ii ImageInstance behavior
        // (plain sampler filtering) — every existing construction keeps its
        // semantics unless it opts into a named kernel.
        Self {
            minify: ResizeFilter::Hardware,
            magnify: ResizeFilter::Hardware,
        }
    }
}

/// Decode one normalized sRGB channel. Used at compile time for byte
/// and rounding-threshold tables, not as a per-fragment operation.
pub const fn decode_display(c: f64) -> f32 {
    if c <= 0.04045 {
        return (c / 12.92) as f32;
    }
    let x = (c + 0.055) / 1.055;
    let square = x * x;
    // x^2.4 = x² times the fifth root of x².
    let mut root = 1.0;
    let mut i = 0;
    while i < 12 {
        root = (4.0 * root + square / (root * root * root * root)) / 5.0;
        i += 1;
    }
    (square * root) as f32
}

/// Shared linear intensities for the 256 possible display channel bytes.
pub static SRGB_TO_LINEAR: [f32; 256] = {
    let mut table = [0.0; 256];
    let mut i = 0;
    while i < table.len() {
        table[i] = decode_display(i as f64 / 255.0);
        i += 1;
    }
    table
};

/// Semantic text styling. Content lives in the text-run resource table
/// (`TextRunEvent`/`TextRunHandle` in [`world`]), never per record: coarse
/// updates must not clone strings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextStyle {
    pub font_size: f32,
    /// Straight sRGB bytes and linear opacity. Glyph masks supply coverage.
    pub color: [u8; 4],
    pub alignment: TextAlign,
}
// ---------------------------------------------------------------------------
// Render world records and deltas
// ---------------------------------------------------------------------------

pub struct ViewData {
    pub origin: [f32; 2],
    pub size: [f32; 2],
}

// ---------------------------------------------------------------------------
// Render targets
// ---------------------------------------------------------------------------

/// Who acquires/presents the target's native surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderTargetKind {
    /// Backend owns acquire/present against a window surface.
    Window,
    /// An external owner (e.g., OpenXR swapchain image) acquires/releases.
    External,
    /// Engine-owned texture; no presentation.
    Offscreen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderTarget {
    pub kind: RenderTargetKind,
    pub width: u32,
    pub height: u32,
}

// ---------------------------------------------------------------------------
// Capabilities (individually probed tiers — never assumed from API level)
// ---------------------------------------------------------------------------

/// Renderer/shader capability tiers reported honestly per backend.
///
/// Vulkan = reference implementation (reports everything probed); WGPU reports its
/// maximum supported subset; CPU reports none of the GPU tiers. Arithmetic support
/// vs interface-storage support for small types is refined at nexa-shader profile
/// time (R5A); these flags gate pipeline creation only — a required-but-absent
/// tier refuses creation with [`RhiError::UnsupportedCapability`], never miscompiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RendererCapabilities {
    // Renderer/GPU-driven tiers
    pub gpu_culling: bool,
    pub indirect_count: bool,
    pub bindless: bool,
    pub buffer_device_address: bool,
    pub mesh_shaders: bool,
    // Shader numeric/subgroup tiers (Vulkan-1.4-mandatory items still probed)
    pub shader_f16: bool,
    pub shader_i8: bool,
    pub shader_i16: bool,
    pub subgroup_ops: bool,
    // Advanced optional tiers
    pub cooperative_matrix: bool,
    pub ray_query: bool,
    pub ray_tracing_pipeline: bool,
}

// ---------------------------------------------------------------------------
// Backend ABI
// ---------------------------------------------------------------------------

/// Preferred presentation mode; backends map to their nearest native mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentModePref {
    Fifo,
    FifoRelaxed,
    Mailbox,
    Immediate,
    Auto,
}

/// Creation parameters handed to an [`RhiFactory`].
#[derive(Debug, Clone)]
pub struct RendererCreateInfo {
    pub viewport: Viewport,
    pub present: PresentModePref,
    /// Debug label used for backend-side object naming/diagnostics.
    pub label: String,
}

impl Default for RendererCreateInfo {
    fn default() -> Self {
        Self {
            viewport: Viewport {
                width: 1280,
                height: 720,
            },
            present: PresentModePref::Auto,
            label: String::new(),
        }
    }
}

/// Backend lifecycle status. Policy (Active/Suspended-equivalents like
/// BackgroundReleased/Restoring) stays above the backend in the frame thread;
/// backends expose only suspend/resume primitives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RendererStatus {
    Active,
    Suspended,
    Shutdown,
}

/// Backend-neutral error type. Non-exhaustive by design.
#[derive(Debug)]
#[non_exhaustive]
pub enum RhiError {
    /// Opaque backend-specific failure (already-formatted diagnostic).
    Backend(String),
    /// A required capability tier is absent on this device.
    UnsupportedCapability(&'static str),
    DeviceLost,
    /// Acquisition failed without a frame. Recreate this surface, not the
    /// shared device. Reported by `render`, not `sync` or `present`.
    SurfaceLost,
    /// Consecutive acquisition validation errors, without confirmed device
    /// loss. Report the error and fall back instead of remaking the same GPU.
    SurfaceValidation { failures: u32 },
    OutOfMemory,
    /// The swapchain is invalid/out-of-date and NO frame reached the surface:
    /// pre-submission failure (acquire path). A successfully presented but
    /// suboptimal frame is `PresentedSuboptimal`, not this.
    SwapchainInvalid,
    /// The frame WAS presented, but the swapchain is suboptimal — the next
    /// configure must use the frame thread's live window extent. Carriers of
    /// this variant must apply presented-success accounting and defer
    /// reconfiguration instead of riding the failed-acquire retry path.
    PresentedSuboptimal,
    InvalidParameter(&'static str),
}

impl std::fmt::Display for RhiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RhiError::Backend(s) => write!(f, "backend error: {s}"),
            RhiError::UnsupportedCapability(t) => {
                write!(f, "unsupported capability tier: {t}")
            }
            RhiError::DeviceLost => write!(f, "device lost"),
            RhiError::SurfaceLost => write!(f, "surface lost; recreate surface"),
            RhiError::SurfaceValidation { failures } => {
                write!(f, "gpu validation streak: surface acquisition failed {failures} times")
            }
            RhiError::OutOfMemory => write!(f, "out of memory"),
            RhiError::SwapchainInvalid => write!(f, "swapchain invalid/out-of-date"),
            RhiError::PresentedSuboptimal => write!(
                f,
                "frame presented; swapchain suboptimal — reconfigure before next present"
            ),
            RhiError::InvalidParameter(w) => write!(f, "invalid parameter: {w}"),
        }
    }
}

impl std::error::Error for RhiError {}

// ---------------------------------------------------------------------------
// Invariants carried from NexaEngine (must survive the renderer rework)
// ---------------------------------------------------------------------------

/// INVARIANT — edge-aware resampling shaders require normalized float sampling.
///
/// `easd.wgsl` and `ea_jinc.wgsl` apply their alpha smoothstep (`a*a*(3-2*a)`)
/// and color math in the [0,1] domain. That is only valid when bound textures
/// return normalized floating-point samples (e.g. `rgba8unorm` /
/// `rgba8unorm-srgb`, where the sampler converts byte 255 -> 1.0). Binding an
/// integer-sampled texture (e.g. `rgba8uint`) to these pipelines is invalid:
/// alpha arrives as raw 0..=255, the smoothstep collapses every a >= 2/255 to
/// transparent, and output silently corrupts. (Origin: 2026-08-25 EASD alpha
/// fix — the CPU port of this kernel shipped exactly that bug because it read
/// raw bytes without normalizing; see `image/easd.rs::easd_downscale_rgba`.)
///
/// Any backend binding/validation layer built on this ABI must reject or
/// assert against non-float-normalized sample types for these pipelines.
/// Result of a neutral two-phase render call. The pending presentation
/// state, when present, remains BACKEND-PRIVATE; the caller completes the
/// frame via [`Rhi::present`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentDisposition {
    /// No frame reached the surface and no frame is pending.
    NoPresent,
    /// Rendering and presentation both succeeded inside `render`.
    PresentedInline,
    /// A finished frame still needs an explicit `present` call.
    PresentReady,
}

/// Display timing parity for paced/late presentation. `last_vblank: None`
/// RESETS vblank tracking (parity with the legacy `set_last_vblank(None)`).
/// `frame_period` carries the presentation cadence as a real
/// [`std::time::Duration`] (parity with the legacy `set_frame_period`),
/// eliminating the u64-anchor conversion limitation entirely.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayTiming {
    pub last_vblank: Option<std::time::Instant>,
    pub frame_period: std::time::Duration,
}

/// Readiness probe result (parity with the legacy engine poll surface).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollReadiness {
    Idle,
    Ready,
}

/// One renderer instance behind the semantic ABI. Steady state may be a
/// single readiness check; changed frames run sync → render → present.
/// Lifecycle ordering belongs to callers.
pub trait Rhi: Send + 'static {
    fn capabilities(&self) -> RendererCapabilities;

    fn resize(&mut self, viewport: Viewport);

    /// Renders `world` state for `frame`. Rendering only: implementations
    /// must never mutate their persistent mirrors from `render`; ALL
    /// persistent mirror mutation belongs to [`Rhi::sync`].
    ///
    /// Two-phase presentation: on [`PresentDisposition::PresentReady`] the
    /// finished frame is held as backend-private pending state until the
    /// caller invokes [`Rhi::present`]. An inline presenter reports
    /// [`PresentDisposition::PresentedInline`] only after presenting.
    fn render(
        &mut self,
        world: &RenderWorld,
        frame: &RenderFrame<'_>,
    ) -> Result<PresentDisposition, RhiError>;

    /// Applies `delta` updates against the backend's persistent mirrors of
    /// `world`. `sync` exclusively owns ALL persistent mirror mutation
    /// (texture uploads, instance/node adoption); [`Rhi::render`] never
    /// touches mirrors.
    ///
    /// Steady state = delta empty AND window not due ⇒ the caller invokes
    /// neither this method nor [`Rhi::present`]. The single-outstanding
    /// pending frame invariant is an ABI-level requirement: a [`Rhi::render`]
    /// issued while a presented-pending frame exists makes the backend
    /// discard and replace it, never queue.
    fn sync(&mut self, world: &RenderWorld, delta: &RenderDelta) -> Result<(), RhiError>;

    /// Completes the frame previously reported as
    /// [`PresentDisposition::PresentReady`] by [`Rhi::render`].
    ///
    /// Steady state = window not due ⇒ not invoked; see [`Rhi::sync`]. The
    /// pending frame is backend-private single-outstanding state.
    ///
    /// On confirmed device loss this returns [`RhiError::DeviceLost`] and the
    /// backend has parked — never dropped — its poisoned surface artifacts per
    /// `docs/external-issues/wgpu-9277-surface-drop-device-loss.md`.
    fn present(&mut self) -> Result<(), RhiError>;

    fn poll_ready(&mut self) -> PollReadiness;
    fn set_display_timing(&mut self, timing: DisplayTiming);
    fn request_frame_capture(&mut self, path: std::path::PathBuf);

    /// Drop GPU resources, retain nothing; reconstruction happens via factory.
    fn suspend(&mut self);

    /// Final release; idempotent. RAII `Drop` on implementations remains the norm.
    fn shutdown(&mut self);

    /// Polling hint for runtimes that need manual progress pumps.
    fn needs_poll(&self) -> bool {
        false
    }

    fn status(&self) -> RendererStatus;

    /// Whether this RHI renders on the CPU. Truth about the *constructed*
    /// renderer, not the *configured* backend: silent GPU→CPU fallbacks
    /// (factory-level or recovery-level) must be reflected here so frame
    /// threads derive pacing/present policy from reality. Default: false.
    fn is_cpu(&self) -> bool {
        false
    }

    /// Whether presentation (`Rhi::present`) blocks on VBlank internally
    /// (e.g. OpenGL WGL SwapBuffers). When true, external host pacing or
    /// redundant scanout waiting must be skipped to avoid double VBlank delays.
    fn is_vsync_blocking(&self) -> bool {
        false
    }

    /// Windows modal size/move drag bridge (2026-09-17 resize-stall root
    /// cause: NVIDIA Vulkan-WSI swapchain presents are submitted during the
    /// OS modal size/move loop but DWM does not composite them until the loop
    /// exits; window-DC writes DO composite live). While active, the
    /// implementation must route render+present through its software-present
    /// path (GDI window-DC writes) so drag frames reach the screen, and fan
    /// `sync` deltas out to every internal arm so no mirror goes stale.
    /// Default: no-op (single-arm RHIs that composite normally).
    fn set_drag_present_bridge(&mut self, _active: bool) {}

    /// True when this RHI's GPU presentation is known NOT to composite
    /// during the Windows modal size/move loop (Vulkan WSI). The frame
    /// thread enables the drag bridge only for windows that need it.
    /// Default: false (presentation composites normally).
    fn needs_drag_present_bridge(&self) -> bool {
        false
    }
}

/// Creates [`Rhi`] instances. NexaEngine receives `Box<dyn Rhi>` and never knows
/// the implementation behind it (the drop-in contract).
pub trait RhiFactory: Send + Sync + 'static {
    fn create(&self, init: RendererCreateInfo) -> Result<Box<dyn Rhi>, RhiError>;
}
