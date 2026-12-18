//! Relocated CPU raster kernels (R3 TRACK A, Design Contract v4.6).
//!
//! Moved VERBATIM from `src/engine/scene/renderer.rs` — panel SDF/gradient
//! math, sprite blit clipping/damage loops, alpha blending, and the painter
//! iteration order are unchanged; only inputs are re-sourced:
//! - `Aabb` → `nexa_render_core::DamageRect` (the same type; `dirty_rect.rs`
//!   re-exports it).
//! - `PanelComponent` + `ButtonState` → `PanelStyle` (+ its `state` field).
//! - inline `SpritePixels` / `TextureStore` → [`TexturePixelMirror`] byte
//!   payloads resolved by generational handle.
//! - legacy `TextRect` → crate-provisional [`crate::text_raster`].
//!
//! Draw order is `world.collect_paint_plan()` ascending `(PaintKey, node)`;
//! producers encode the legacy interleaving (entity ascending, then
//! panel→sprite→text per entity) in the keys themselves.

use nexa_render_core::{DamageRect, PaintSlot, RenderWorld};

use crate::mirror::TexturePixelMirror;
use crate::text_raster::PreparedText;

/// Exact per-pixel source-over blend from the legacy sprite kernel
/// (`renderer.rs::blit_sprite_rect` inner loop). Shared by the word-source and
/// BGRA-byte-source blits so the formula exists once and cannot diverge.
#[inline(always)]
const fn blend_bgra_word(d: u32, s: u32) -> u32 {
    let alpha = (s >> 24) & 0xFF;
    if alpha == 255 {
        s
    } else if alpha > 0 {
        let db = d & 0xFF;
        let dg = (d >> 8) & 0xFF;
        let dr = (d >> 16) & 0xFF;
        let sb = s & 0xFF;
        let sg = (s >> 8) & 0xFF;
        let sr = (s >> 16) & 0xFF;
        let a = alpha as u32;
        let inv_a = 255 - a;
        let r = (sr * a + dr * inv_a) / 255;
        let g = (sg * a + dg * inv_a) / 255;
        let b = (sb * a + db * inv_a) / 255;
        0xFF000000 | (r << 16) | (g << 8) | b
    } else {
        d
    }
}

/// Clip-bound single-sprite blit kernel: the `&[u32]` word form, used by the
/// word-path sprite tests and kept for the legacy seam's callers.
#[allow(dead_code)] // word-form blit kernel; test-only callers for now
fn blit_sprite_rect(
    dst: &mut [u32],
    dst_w: u32,
    src_x: i32,
    src_y: i32,
    src: &[u32],
    src_w: u32,
    opaque: bool,
    clip_left: i32,
    clip_top: i32,
    clip_right: i32,
    clip_bottom: i32,
) {
    if clip_left >= clip_right || clip_top >= clip_bottom {
        return;
    }

    let vis_w = (clip_right - clip_left) as u32;
    let vis_h = (clip_bottom - clip_top) as u32;

    let src_off_x = (clip_left - src_x) as u32;
    let src_off_y = (clip_top - src_y) as u32;
    let dst_start_x = clip_left as u32;
    let dst_start_y = clip_top as u32;

    for row in 0..vis_h {
        let dst_idx = (dst_start_y + row) as usize * dst_w as usize + dst_start_x as usize;
        let src_idx = (src_off_y + row) as usize * src_w as usize + src_off_x as usize;
        if dst_idx.checked_add(vis_w as usize).is_none()
            || src_idx.checked_add(vis_w as usize).is_none()
        {
            return;
        }
        let dst_row = &mut dst[dst_idx..dst_idx + vis_w as usize];
        let src_row = &src[src_idx..src_idx + vis_w as usize];
        if opaque {
            dst_row.copy_from_slice(src_row);
            continue;
        }
        for (d, &s) in dst_row.iter_mut().zip(src_row.iter()) {
            *d = blend_bgra_word(*d, s);
        }
    }
}

/// Byte-source twin of [`blit_sprite_rect`]: identical clip skeleton and blend
/// math; source words are decoded little-endian from tightly packed BGRA bytes
/// (the mirror's storage shape). The upfront length guards run in word units
/// exactly like the original, so indexing cannot go out of bounds.
///
/// Test-only: the live CPU image draw now scales the source into the node
/// extent (`blit_sprite_bytes_scaled`, GPU parity); this 1:1 kernel remains as
/// the differential reference for the word-form/byte-form parity tests.
#[cfg(test)]
fn blit_sprite_bytes_rect(
    dst: &mut [u32],
    dst_w: u32,
    src_x: i32,
    src_y: i32,
    src: &[u8],
    src_w: u32,
    opaque: bool,
    clip_left: i32,
    clip_top: i32,
    clip_right: i32,
    clip_bottom: i32,
) {
    if clip_left >= clip_right || clip_top >= clip_bottom {
        return;
    }

    let vis_w = (clip_right - clip_left) as u32;
    let vis_h = (clip_bottom - clip_top) as u32;

    let src_off_x = (clip_left - src_x) as u32;
    let src_off_y = (clip_top - src_y) as u32;
    let dst_start_x = clip_left as u32;
    let dst_start_y = clip_top as u32;

    #[inline(always)]
    fn src_word(bytes: &[u8], word_index: usize) -> u32 {
        let o = word_index * 4;
        u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]])
    }

    for row in 0..vis_h {
        let dst_idx = (dst_start_y + row) as usize * dst_w as usize + dst_start_x as usize;
        let src_idx = (src_off_y + row) as usize * src_w as usize + src_off_x as usize;
        if dst_idx.checked_add(vis_w as usize).is_none()
            || src_idx.checked_add(vis_w as usize).is_none()
        {
            return;
        }
        let dst_row = &mut dst[dst_idx..dst_idx + vis_w as usize];
        if opaque {
            for (col, d) in dst_row.iter_mut().enumerate() {
                *d = src_word(src, src_idx + col);
            }
            continue;
        }
        for (col, d) in dst_row.iter_mut().enumerate() {
            *d = blend_bgra_word(*d, src_word(src, src_idx + col));
        }
    }
}

/// Blit a pre-rendered BGRA sprite to the framebuffer with alpha blending and clipping.
#[allow(dead_code)] // word-form sprite blit; test-only callers for now
fn blit_sprite(
    dst: &mut [u32],
    dst_w: u32,
    dst_h: u32,
    src_x: i32,
    src_y: i32,
    src: &[u32],
    src_w: u32,
    src_h: u32,
    opaque: bool,
    dirty_rects: &[DamageRect],
) {
    if src_w == 0 || src_h == 0 {
        return;
    }

    let Some(dst_len) = dst_w
        .checked_mul(dst_h)
        .and_then(|pixels| usize::try_from(pixels).ok())
    else {
        return;
    };
    let Some(src_len) = src_w
        .checked_mul(src_h)
        .and_then(|pixels| usize::try_from(pixels).ok())
    else {
        return;
    };
    if dst.len() < dst_len || src.len() < src_len {
        return;
    }

    let dst_w_i32 = dst_w as i32;
    let dst_h_i32 = dst_h as i32;

    if dirty_rects.is_empty() {
        let clip_left = src_x.max(0);
        let clip_top = src_y.max(0);
        let clip_right = (i64::from(src_x) + i64::from(src_w))
            .min(i64::from(dst_w_i32))
            .max(0) as i32;
        let clip_bottom = (i64::from(src_y) + i64::from(src_h))
            .min(i64::from(dst_h_i32))
            .max(0) as i32;
        blit_sprite_rect(
            dst,
            dst_w,
            src_x,
            src_y,
            src,
            src_w,
            opaque,
            clip_left,
            clip_top,
            clip_right,
            clip_bottom,
        );
    } else {
        for dr in dirty_rects {
            let clip_left = src_x.max(0).max(dr.x);
            let clip_top = src_y.max(0).max(dr.y);
            let clip_right = (i64::from(src_x) + i64::from(src_w))
                .min(i64::from(dst_w_i32))
                .min(i64::from(dr.x) + i64::from(dr.w))
                .max(0) as i32;
            let clip_bottom = (i64::from(src_y) + i64::from(src_h))
                .min(i64::from(dst_h_i32))
                .min(i64::from(dr.y) + i64::from(dr.h))
                .max(0) as i32;
            blit_sprite_rect(
                dst,
                dst_w,
                src_x,
                src_y,
                src,
                src_w,
                opaque,
                clip_left,
                clip_top,
                clip_right,
                clip_bottom,
            );
        }
    }
}

/// Single source of truth for aspect-ratio-preserving fit — parity copy of
/// `nexa-render-wgpu::rhi::fit_aspect` (itself a verbatim copy of the
/// engine's `fast_resize::fit_aspect`). Kept local so the CPU backend has no
/// engine-side dependency.
fn fit_aspect(src_w: u32, src_h: u32, target_w: u32, target_h: u32) -> (u32, u32) {
    let src_aspect = f64::from(src_w) / f64::from(src_h.max(1));
    let target_aspect = f64::from(target_w) / f64::from(target_h.max(1));
    if src_aspect < target_aspect {
        let h = target_h.max(1);
        (((f64::from(h) * src_aspect).round() as u32).max(1).min(target_w), h)
    } else {
        let w = target_w.max(1);
        (w, ((f64::from(w) / src_aspect).round() as u32).max(1).min(target_h))
    }
}

/// Blit a BGRA/RGBA byte-payload texture SCALED into a `dw`×`dh` destination
/// rectangle at `(rx, ry)`, aspect preserved by the caller.
///
/// Mirrors the GPU `PaintSlot::Image` draw (`nexa-render-wgpu/src/rhi.rs`):
/// `fit_aspect(src, record.w, record.h)` → centered placement → sampled draw.
/// The CPU arm previously blitted 1:1 at the node origin, so zoom changed the
/// node geometry while pixels stayed native-sized (no fit, no scale).
///
/// Sampling: nearest when magnifying (or at 1:1), a bounded ≤2×2 box average
/// when minifying so a large source downscaled to the viewport does not alias.
/// `ImageInstance.resampling` is instance-scoped policy the CPU mirror has no
/// derived-resize cache for; this is the honest CPU approximation of the GPU
/// `Hardware` sampler class. Every write is bounds-clipped against the
/// destination surface and every source read against the packed payload.
#[allow(clippy::too_many_arguments)]
fn blit_sprite_bytes_scaled(
    dst: &mut [u32],
    dst_w: u32,
    dst_h: u32,
    rx: i64,
    ry: i64,
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dw: u32,
    dh: u32,
    opaque: bool,
    dirty_rects: &[DamageRect],
    band: &mut LinearBand,
) {
    if src_w == 0 || src_h == 0 || dw == 0 || dh == 0 {
        return;
    }
    let Some(dst_len) = dst_w
        .checked_mul(dst_h)
        .and_then(|pixels| usize::try_from(pixels).ok())
    else {
        return;
    };
    let Some(src_pixels) = src_w
        .checked_mul(src_h)
        .and_then(|pixels| usize::try_from(pixels).ok())
    else {
        return;
    };
    if dst.len() < dst_len || src.len() < src_pixels * 4 {
        return;
    }

    // Caller supplies a single disjoint piece or the full frame.
    debug_assert!(dirty_rects.len() <= 1);
    let dr = dirty_rects.first().copied().unwrap_or(DamageRect::new(0, 0, dst_w, dst_h));
    let clip_left = i64::from(dr.x).max(rx).max(0);
    let clip_top = i64::from(dr.y).max(ry).max(i64::from(band.top));
    let clip_right = (i64::from(dr.x) + i64::from(dr.w))
        .min(rx + i64::from(dw)).min(i64::from(dst_w));
    let clip_bottom = (i64::from(dr.y) + i64::from(dr.h))
        .min(ry + i64::from(dh)).min(i64::from(dst_h.min(band.bottom)));
    if clip_left >= clip_right || clip_top >= clip_bottom {
        return;
    }

    let sx_scale = src_w as f32 / dw as f32;
    let sy_scale = src_h as f32 / dh as f32;
    // Bounded box average while minifying (≤2 taps/axis) so a large source
    // downscaled to the viewport does not alias; nearest when magnifying.
    let minify = sx_scale > 1.0 || sy_scale > 1.0;
    let tap_x = if sx_scale > 1.5 { 2usize } else { 1 };
    let tap_y = if sy_scale > 1.5 { 2usize } else { 1 };

    for py in clip_top..clip_bottom {
        let sy0 = ((py.abs_diff(ry) as f32 + 0.5) * sy_scale) as usize;
        let sy0 = sy0.min(src_h as usize - 1);
        let dst_row = py as usize * dst_w as usize;
        for px in clip_left..clip_right {
            let sx0 = ((px.abs_diff(rx) as f32 + 0.5) * sx_scale) as usize;
            let sx0 = sx0.min(src_w as usize - 1);
            let word = if !minify {
                let i = (sy0 * src_w as usize + sx0) * 4;
                u32::from_le_bytes([src[i], src[i + 1], src[i + 2], src[i + 3]])
            } else {
                // Average a ≤2×2 source box (clamped to the payload).
                let (mut a, mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32, 0u32);
                for ty in 0..tap_y {
                    let sy = (sy0 + ty).min(src_h as usize - 1);
                    for tx in 0..tap_x {
                        let sx = (sx0 + tx).min(src_w as usize - 1);
                        let i = (sy * src_w as usize + sx) * 4;
                        a += src[i + 3] as u32;
                        r += src[i + 2] as u32;
                        g += src[i + 1] as u32;
                        b += src[i] as u32;
                        n += 1;
                    }
                }
                let n = n.max(1);
                (((a / n) & 0xFF) << 24)
                    | (((r / n) & 0xFF) << 16)
                    | (((g / n) & 0xFF) << 8)
                    | ((b / n) & 0xFF)
            };
            let d = dst_row + px as usize;
            if !opaque && word >> 24 == 0 {
                continue;
            }
            if band.active {
                band.resolve_one(d, &mut dst[d]);
            }
            dst[d] = if opaque {
                // Verbatim copy, matching the legacy byte blit and the GPU
                // opaque draw (blending disabled, payload alpha ignored).
                word
            } else {
                blend_bgra_word(dst[d], word)
            };
        }
    }
}

/// Byte-payload twin of [`blit_sprite`] for mirror-resolved textures: same
/// guards in word units against the packed byte payload.
///
/// Test-only: superseded in production by [`blit_sprite_bytes_scaled`] (the
/// GPU-parity fit+scale draw); retained as the 1:1 differential reference for
/// the word-form/byte-form parity tests.
#[cfg(test)]
fn blit_sprite_bytes(
    dst: &mut [u32],
    dst_w: u32,
    dst_h: u32,
    src_x: i32,
    src_y: i32,
    src: &[u8],
    src_w: u32,
    src_h: u32,
    opaque: bool,
    dirty_rects: &[DamageRect],
) {
    if src_w == 0 || src_h == 0 {
        return;
    }

    let Some(dst_len) = dst_w
        .checked_mul(dst_h)
        .and_then(|pixels| usize::try_from(pixels).ok())
    else {
        return;
    };
    let Some(src_len) = src_w
        .checked_mul(src_h)
        .and_then(|pixels| usize::try_from(pixels).ok())
    else {
        return;
    };
    // Guard in word units against the actual payload so an undersized upload
    // can never panic below.
    if dst.len() < dst_len || src.len() < src_len * 4 {
        return;
    }

    let dst_w_i32 = dst_w as i32;
    let dst_h_i32 = dst_h as i32;

    if dirty_rects.is_empty() {
        let clip_left = src_x.max(0);
        let clip_top = src_y.max(0);
        let clip_right = (i64::from(src_x) + i64::from(src_w))
            .min(i64::from(dst_w_i32))
            .max(0) as i32;
        let clip_bottom = (i64::from(src_y) + i64::from(src_h))
            .min(i64::from(dst_h_i32))
            .max(0) as i32;
        blit_sprite_bytes_rect(
            dst,
            dst_w,
            src_x,
            src_y,
            src,
            src_w,
            opaque,
            clip_left,
            clip_top,
            clip_right,
            clip_bottom,
        );
    } else {
        for dr in dirty_rects {
            let clip_left = src_x.max(0).max(dr.x);
            let clip_top = src_y.max(0).max(dr.y);
            let clip_right = (i64::from(src_x) + i64::from(src_w))
                .min(i64::from(dst_w_i32))
                .min(i64::from(dr.x) + i64::from(dr.w))
                .max(0) as i32;
            let clip_bottom = (i64::from(src_y) + i64::from(src_h))
                .min(i64::from(dst_h_i32))
                .min(i64::from(dr.y) + i64::from(dr.h))
                .max(0) as i32;
            blit_sprite_bytes_rect(
                dst,
                dst_w,
                src_x,
                src_y,
                src,
                src_w,
                opaque,
                clip_left,
                clip_top,
                clip_right,
                clip_bottom,
            );
        }
    }
}

// Count the 16 subpixel centers in [lo, hi) within one pixel.
#[inline]
fn covered_span(lo: f32, hi: f32) -> f32 {
    let start = (lo * 16.0 - 0.5).ceil().clamp(0.0, 16.0);
    let end = (hi * 16.0 - 0.5).ceil().clamp(0.0, 16.0);
    (end - start).max(0.0)
}

// Snap to the equivalent half-open sample boundary *before* translating
// by whole pixels. An exact half-step belongs to the leading edge.
fn grid_origin(origin: f32) -> f32 {
    let t = origin * 16.0;
    let cell = t.floor();
    (cell + f32::from(t > cell + 0.5)) / 16.0
}

// Only boundary pixels reach here. Straight edges need no circle samples.
fn panel_edge_coverage(left: f32, top: f32, right: f32, bottom: f32, r: f32) -> f32 {
    if r == 0.0 || (left <= -r && right >= r + 1.0) || (top <= -r && bottom >= r + 1.0) {
        return covered_span(left, right) * covered_span(top, bottom) / 256.0;
    }
    let mut hits = 0.0;
    for j in 0..16 {
        let y = (j as f32 + 0.5) / 16.0;
        if y >= top && y < bottom {
            let dy = (r - (y - top).min(bottom - y)).max(0.0);
            let inset = r - (r * r - dy * dy).max(0.0).sqrt();
            hits += covered_span(left + inset, right - inset);
        }
    }
    hits / 256.0
}

// For very large corners even a single f32 ULP can exceed a sample step.
// Keep the entire distance test (including center rejection) in f64.
fn large_corner_coverage(x: f64, y: f64, w: u32, h: u32, radius: f64) -> (f32, f32) {
    let (w, h) = (f64::from(w), f64::from(h));
    let r = radius.min(w.min(h) * 0.5);
    let distance = |u: f64, v: f64| {
        let dx = (r - u.min(w - u)).max(0.0);
        let dy = (r - v.min(h - v)).max(0.0);
        dx * dx + dy * dy
    };
    let center = distance(x + 0.5, y + 0.5);
    let dist = (center.sqrt() - r) as f32;
    if center > (r + 1.0).powi(2) {
        return (0.0, dist);
    }
    if center < (r - 1.0).powi(2) {
        return (1.0, dist);
    }
    let mut hits = 0;
    for j in 0..16 {
        let v = y + (f64::from(j) + 0.5) / 16.0;
        for i in 0..16 {
            let u = x + (f64::from(i) + 0.5) / 16.0;
            hits += i32::from(u >= 0.0 && u < w && v >= 0.0 && v < h && distance(u, v) <= r * r);
        }
    }
    (hits as f32 / 256.0, dist)
}

use nexa_render_core::{SRGB_TO_LINEAR as DECODE, decode_display};

// 12-bit linear input: nearest-entry error is at most 0.403 display
// bytes, even on the steepest (12.92) part of the sRGB curve.
static ENCODE: [u8; 4097] = {
    let mut table = [0; 4097];
    let mut i = 0;
    let mut byte = 0;
    let mut threshold = decode_display(0.5 / 255.0);
    while i < table.len() {
        if byte < 255 && i as f32 / 4096.0 >= threshold {
            byte += 1;
            threshold = decode_display((byte as f64 + 0.5) / 255.0);
        }
        table[i] = byte;
        i += 1;
    }
    table
};

fn encode_panel(linear: f32) -> u32 {
    ENCODE[(linear.clamp(0., 1.) * 4096.0 + 0.5) as usize] as u32
}

fn resolve_panel_edge(src: f32, dst: u32, alpha: f32) -> u32 {
    let background = DECODE[(dst & 255) as usize];
    encode_panel(background + (src.clamp(0., 1.) - background) * alpha)
}

/// Straight linear RGB over an opaque display-encoded destination. Caller
/// supplies coverage times opacity in [0,1] and owns the high byte.
#[inline]
pub fn blend_linear_pixel(rgb: [f32; 3], dst: u32, alpha: f32) -> u32 {
    let [r, g, b] = rgb;
    resolve_panel_edge(b, dst, alpha)
        | (resolve_panel_edge(g, dst >> 8, alpha) << 8)
        | (resolve_panel_edge(r, dst >> 16, alpha) << 16)
}

/// Reused linear storage for a horizontal band, not a full-window allocation.
/// A bit per pixel tracks unresolved contributions. Legacy bitmap draws
/// resolve only the pixels they actually overwrite.
pub(crate) struct LinearBand {
    pixels: Vec<[f32; 3]>,
    bits: Vec<u64>,
    ready: Vec<u64>,
    base: usize,
    pub(crate) top: u32,
    pub(crate) bottom: u32,
    active: bool,
}

impl Default for LinearBand {
    fn default() -> Self {
        Self {
            pixels: Vec::new(), bits: Vec::new(), ready: Vec::new(), base: 0,
            top: 0, bottom: u32::MAX, active: false,
        }
    }
}

impl LinearBand {
    const CAPACITY: usize = 256 * 1024;

    fn begin(&mut self, width: usize, top: u32, bottom: u32, active: bool) {
        self.top = top;
        self.bottom = bottom;
        self.active = active;
        self.base = top as usize * width;
        if active {
            let capacity = width.max(Self::CAPACITY);
            if self.pixels.len() < capacity {
                self.pixels.resize(capacity, [0.; 3]);
                self.bits.resize(capacity.div_ceil(64), 0);
                self.ready.resize(capacity.div_ceil(64), 0);
            }
        }
    }

    #[inline]
    pub(crate) fn over(&mut self, index: usize, dst: &mut u32, rgb: [f32; 3], alpha: f32, high: u32) {
        if !self.active {
            *dst = high | blend_linear_pixel(rgb, *dst, alpha);
            return;
        }
        let i = index - self.base;
        let bit = 1u64 << (i % 64);
        let word = &mut self.bits[i / 64];
        let pixel = &mut self.pixels[i];
        if alpha == 1. {
            *pixel = rgb;
        } else {
            if (*word | self.ready[i / 64]) & bit == 0 {
                let [_, r, g, b] = dst.to_be_bytes();
                *pixel = [r, g, b].map(|c| DECODE[c as usize]);
            }
            for c in 0..3 {
                pixel[c] += (rgb[c] - pixel[c]) * alpha;
            }
        }
        *word |= bit;
        *dst = high;
    }

    // An opaque span can publish its encoded value immediately. Keep the
    // exact linear background for later blends without re-encoding at finish.
    fn opaque(&mut self, start: usize, span: &mut [u32], rgb: [f32; 3]) {
        let [r, g, b] = rgb.map(encode_panel);
        span.fill((r << 16) | (g << 8) | b);
        if !self.active { return; }
        let mut i = start - self.base;
        let end = i + span.len();
        self.pixels[i..end].fill(rgb);
        while i < end {
            let next = (i | 63) + 1;
            let mask = (u64::MAX << (i % 64)) & (u64::MAX >> next.saturating_sub(end));
            self.ready[i / 64] |= mask;
            self.bits[i / 64] &= !mask;
            i = next;
        }
    }

    #[inline]
    fn encode(&self, i: usize) -> u32 {
        let [r, g, b] = self.pixels[i].map(encode_panel);
        (r << 16) | (g << 8) | b
    }

    pub(crate) fn resolve_one(&mut self, index: usize, dst: &mut u32) {
        if !self.active { return; }
        let i = index - self.base;
        let bit = 1u64 << (i % 64);
        self.ready[i / 64] &= !bit;
        if self.bits[i / 64] & bit != 0 {
            *dst |= self.encode(i);
            self.bits[i / 64] &= !bit;
        }
    }

    fn finish(&mut self, dst: &mut [u32], width: usize) {
        if !self.active { return; }
        let len = width * (self.bottom - self.top) as usize;
        for k in 0..len.div_ceil(64) {
            self.ready[k] = 0;
            let mut bits = std::mem::take(&mut self.bits[k]);
            while bits != 0 {
                let i = k * 64 + bits.trailing_zeros() as usize;
                dst[self.base + i] |= self.encode(i);
                bits &= bits - 1;
            }
        }
    }
}

// Classify the covered samples, not the center of a partly covered ring.
// The last local row is entirely outside the inset shape.
fn stroke_weights(px: i32, py: i32, x: f32, y: f32, w: u32, h: u32, radius: f32,
                  outer: f32) -> (f32, f32) {
    let u = f64::from(px) - f64::from(x);
    let v = f64::from(py) - f64::from(y);
    let right = f64::from(w) - u;
    let bottom = f64::from(h) - v;
    if radius < 0. {
        let low = bottom <= 1.5;
        let side = !low && (u < 0.5 || v < 0.5 || right <= 1.5);
        return (f32::from(side), f32::from(low));
    }
    let r = f64::from(radius).min(f64::from(w.min(h)) * 0.5);
    let inner = if w <= 2 || h <= 2 {
        0.
    } else if r > 8192. {
        large_corner_coverage(u - 1., v - 1., w - 2, h - 2, r - 1.).0
    } else if r <= 1. || (u >= r && right >= r + 1.) || (v >= r && bottom >= r + 1.) {
        // Preserve the leading half-step tie before integer translation.
        let left = f64::from(grid_origin(x)) - f64::from(px);
        let top = f64::from(grid_origin(y)) - f64::from(py);
        covered_span((left + 1.) as f32, (left + f64::from(w) - 1.) as f32)
            * covered_span((top + 1.) as f32, (top + f64::from(h) - 1.) as f32) / 256.
    } else {
        panel_edge_coverage((1. - u) as f32, (1. - v) as f32, (right - 1.) as f32,
                            (bottom - 1.) as f32, (r - 1.).max(0.) as f32)
    };
    let ring = (outer - inner).max(0.);
    if bottom >= 2. { return (ring, 0.); }
    if bottom <= 1. { return (0., ring); }
    let mut hits = 0.;
    for j in 0..16 {
        let t = (f64::from(j) + 0.5) / 16.;
        if t < bottom - 1. || t + v < 0. { continue; }
        let dy = (r - (t + v).min(bottom - t)).max(0.);
        let inset = r - (r * r - dy * dy).max(0.).sqrt();
        let first = ((inset - u) * 16. - 0.5).ceil().clamp(0., 16.);
        let last = ((right - inset) * 16. - 0.5).ceil().clamp(0., 16.);
        hits += (last - first).max(0.) as f32;
    }
    let lower = (hits / 256.).min(ring);
    (ring - lower, lower)
}

fn draw_panel_rect(
    buffer: &mut [u32],
    buf_w: u32,
    _buf_h: u32,
    x: f32,
    y: f32,
    w: u32,
    h: u32,
    style: &nexa_render_core::PanelStyle,
    clip_left: i32,
    clip_top: i32,
    clip_right: i32,
    clip_bottom: i32,
    band: &mut LinearBand,
) {
    if clip_left >= clip_right || clip_top >= clip_bottom {
        return;
    }

    let wf = w as f32;
    let hf = h as f32;
    let borderless = style.border_top_sides.is_none() && style.border_bottom.is_none();
    // min leaves the negative hard-edge sentinel unchanged.
    let radius = style.radius.min(wf.min(hf) * 0.5);
    let hard = radius < 0.0;
    let sample = 0.5;
    let right_edge = (f64::from(x) + f64::from(w)) as f32;
    let bottom_edge = (f64::from(y) + f64::from(h)) as f32;
    let grid_x = grid_origin(x);
    let grid_y = grid_origin(y);
    let brightness = style.brightness();

    let inset = radius.max(2.0);
    let inner_start = (x + inset).ceil() as i32;
    let inner_end = (right_edge - inset).floor() as i32;
    for py in clip_top..clip_bottom {
        let pyf = py as f32 + sample;
        let local_y = pyf - y;
        let gradient = (local_y / hf.max(1.0)).clamp(0.0, 1.0);
        let opacity = style.top_color[3] + (style.bottom_color[3] - style.top_color[3]) * gradient;
        if opacity <= 0.0 && borderless {
            continue;
        }
        let shade = |i: usize| {
            let mut c = (style.top_color[i] * (1.0 - gradient) + style.bottom_color[i] * gradient)
                * brightness;
            if hard {
                return c;
            }
            if local_y < hf * 0.25 {
                let highlight = 1.0 - 4.0 * gradient;
                c = c * (1.0 - highlight * 0.35) + highlight * 0.35;
            }
            if local_y > hf * 0.75 {
                let shadow = 4.0 * gradient - 3.0;
                c *= 1.0 - shadow * 0.15;
            }
            c
        };
        let base = [shade(0), shade(1), shade(2)];
        // Coverage is one throughout this span, independently of opacity.
        let flat = hard && borderless;
        let left = if flat { clip_left } else { inner_start.max(clip_left) };
        let right = if flat { clip_right } else { inner_end.min(clip_right) };
        let mut edges = [(clip_left, clip_right), (0, 0)];
        if left < right && (flat || (local_y >= 2.0 && bottom_edge - pyf >= 2.0))
        {
            let row = py as usize * buf_w as usize;
            if let Some(span) = buffer.get_mut(row + left as usize..row + right as usize) {
                if opacity == 1.0 {
                    band.opaque(row + left as usize, span, base.map(|v| v.clamp(0., 1.)));
                } else if opacity > 0. && band.active {
                    let rgb = base.map(|v| v.clamp(0., 1.));
                    for (i, pixel) in span.iter_mut().enumerate() {
                        band.over(row + left as usize + i, pixel, rgb, opacity, 0);
                    }
                } else if opacity > 0. {
                    for pixel in span {
                        *pixel = blend_linear_pixel(base, *pixel, opacity);
                    }
                }
                edges = [(clip_left, left), (right, clip_right)];
            }
        }
        for px in (edges[0].0..edges[0].1).chain(edges[1].0..edges[1].1) {
            let pxf = px as f32 + sample;
            let dx = radius - (pxf - x).min(right_edge - pxf);
            let dy = radius - local_y.min(bottom_edge - pyf);
            let mut dist = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt() + dx.max(dy).min(0.0)
                - radius;
            let large = radius > 8192.0;
            if !large && dist > 2.0 {
                continue;
            }

            let aa = if large {
                let (coverage, precise_dist) = large_corner_coverage(
                    f64::from(px) - f64::from(x), f64::from(py) - f64::from(y),
                    w, h, f64::from(style.radius),
                );
                dist = precise_dist;
                coverage
            } else if hard {
                1.0 // half-open center bounds already applied by draw_panel
            } else {
                // Furthest 16x16 sample lies < 0.664 px from center.
                if dist >= 0.664 {
                    continue;
                } else if dist <= -0.664 {
                    1.0
                } else {
                    // Subtract integer pixel coordinates before adding the
                    // origin so wide panels retain fractional trailing edges.
                    let straight = radius == 0.0 || dx <= -0.5 || dy <= -0.5;
                    let (ox, oy) = if straight { (grid_x, grid_y) } else { (x, y) };
                    panel_edge_coverage(
                        ox - px as f32,
                        oy - py as f32,
                        ((f64::from(ox) + f64::from(w)) - f64::from(px)) as f32,
                        ((f64::from(oy) + f64::from(h)) - f64::from(py)) as f32,
                        radius,
                    )
                }
            };
            let [mut r, mut g, mut b] = base;
            if !hard && dist > -2.0 {
                let glow = (1.0 + dist.min(0.) / 2.0) * 0.35;
                r = r * (1.0 - glow) + glow;
                g = g * (1.0 - glow) + glow;
                b = b * (1.0 - glow) + glow;
            }

            if aa == 0. { continue; }
            let mut rgb = [r, g, b].map(|v| v.clamp(0., 1.));
            let mut alpha = aa * opacity;
            if !borderless && (hard || dist > -1.665) {
                let (sides, lower) = stroke_weights(px, py, x, y, w, h, style.radius, aa);
                let mut fill = aa;
                let mut premul = [0.; 3];
                let mut stroke_alpha = 0.;
                for (color, weight) in [(style.border_top_sides, sides), (style.border_bottom, lower)] {
                    if let Some(color) = color {
                        fill -= weight;
                        let a = weight * color[3];
                        stroke_alpha += a;
                        for c in 0..3 { premul[c] += a * color[c]; }
                    }
                }
                let a = fill.max(0.) * opacity;
                alpha = a + stroke_alpha;
                if alpha > 0. {
                    for c in 0..3 { rgb[c] = (rgb[c] * a + premul[c]) / alpha; }
                }
            }
            if alpha <= 0. { continue; }
            let index = py as usize * buf_w as usize + px as usize;
            let Some(pixel) = buffer.get_mut(index) else {
                continue;
            };
            band.over(index, pixel, rgb, alpha, 0);
        }
    }
}

struct FrameDamage {
    pieces: [DamageRect; 1024],
    count: Option<Option<usize>>,
}

impl FrameDamage {
    fn new() -> Self {
        Self { pieces: [DamageRect::new(0, 0, 0, 0); 1024], count: None }
    }

    fn resolve(&mut self, damage: &[DamageRect], w: u32, h: u32) -> Option<&[DamageRect]> {
        let count = *self.count.get_or_insert_with(|| {
            DamageRect::partition(damage, w, h, &mut self.pieces)
        });
        count.map(|n| &self.pieces[..n])
    }
}

#[cfg(test)]
fn draw_panel(
    buffer: &mut [u32], buf_w: u32, buf_h: u32, x: f32, y: f32, w: u32, h: u32,
    style: &nexa_render_core::PanelStyle, dirty_rects: &[DamageRect],
) {
    draw_panel_cached(buffer, buf_w, buf_h, x, y, w, h, style, dirty_rects,
                      &mut FrameDamage::new(), &mut LinearBand::default());
}

fn draw_panel_cached(
    buffer: &mut [u32],
    buf_w: u32,
    buf_h: u32,
    x: f32,
    y: f32,
    w: u32,
    h: u32,
    style: &nexa_render_core::PanelStyle,
    dirty_rects: &[DamageRect],
    cache: &mut FrameDamage,
    band: &mut LinearBand,
) {
    if w == 0 || h == 0 {
        return;
    }

    let bounds = |origin: f32, size: u32, limit: u32| {
        let lo = f64::from(origin);
        let hi = lo + f64::from(size);
        let (start, end) = if style.radius < 0.0 {
            ((lo - 0.5).ceil(), (hi - 0.5).ceil())
        } else {
            (lo.floor(), hi.ceil())
        };
        ((start as i32).max(0), (end as i32).min(limit as i32))
    };
    let (x_start, x_end) = bounds(x, w, buf_w);
    let (y_start, y_end) = bounds(y, h, buf_h.min(band.bottom));
    let y_start = y_start.max(band.top as i32);
    if y_start >= y_end { return; }
    let mut paint = |left, top, right, bottom| {
        draw_panel_rect(
            buffer, buf_w, buf_h, x, y, w, h, style, left, top, right, bottom, band,
        );
    };
    if dirty_rects.is_empty() {
        paint(x_start, y_start, x_end, y_end);
        return;
    }
    // A covering clip subsumes every other clip. Otherwise sweep only
    // bands where the active set changes; OR spans in fixed-width tiles.
    // No per-row rescanning, per-clip heap scratch, or duplicate blending.
    let mut top = y_end;
    let mut single = None;
    let mut multiple = false;
    for dr in dirty_rects {
        let left = x_start.max(dr.x);
        let right = x_end.min(dr.x.saturating_add_unsigned(dr.w));
        let start = y_start.max(dr.y);
        let end = y_end.min(dr.y.saturating_add_unsigned(dr.h));
        if left >= right || start >= end {
            continue;
        }
        if dirty_rects.len() == 1 || (left, start, right, end) == (x_start, y_start, x_end, y_end) {
            paint(left, start, right, end);
            return;
        }
        top = top.min(start);
        multiple |= single.is_some();
        single = Some((left, start, right, end));
    }
    if !multiple {
        if let Some((left, start, right, end)) = single {
            paint(left, start, right, end);
        }
        return;
    }
    if let Some(pieces) = cache.resolve(dirty_rects, buf_w, buf_h) {
        for dr in pieces {
            paint(
                x_start.max(dr.x),
                y_start.max(dr.y),
                x_end.min(dr.x.saturating_add_unsigned(dr.w)),
                y_end.min(dr.y.saturating_add_unsigned(dr.h)),
            );
        }
        return;
    }
    while top < y_end {
        let mut bottom = y_end;
        let mut first = x_end;
        let mut last = x_start;
        for dr in dirty_rects {
            let left = x_start.max(dr.x);
            let right = x_end.min(dr.x.saturating_add_unsigned(dr.w));
            let end = dr.y.saturating_add_unsigned(dr.h);
            if left >= right || end <= top || dr.h == 0 {
                continue;
            }
            if dr.y > top {
                bottom = bottom.min(dr.y);
            } else {
                bottom = bottom.min(end);
                first = first.min(left);
                last = last.max(right);
            }
        }
        while first < last {
            let end = last.min(first.saturating_add(4096));
            let mut masks = [0u128; 32];
            for dr in dirty_rects {
                if dr.y > top || dr.y.saturating_add_unsigned(dr.h) <= top {
                    continue;
                }
                let mut a = first.max(dr.x) - first;
                let b = end.min(dr.x.saturating_add_unsigned(dr.w)).saturating_sub(first);
                while a < b {
                    let next = b.min((a | 127) + 1);
                    masks[a as usize / 128] |= (u128::MAX >> (128 - (next - a))) << (a % 128);
                    a = next;
                }
            }
            let count = (end - first + 127) as usize / 128;
            for (i, &bits) in masks[..count].iter().enumerate() {
                let offset = first + i as i32 * 128;
                let mut mask = bits;
                while mask != 0 {
                    let a = mask.trailing_zeros();
                    let b = a + (mask >> a).trailing_ones();
                    paint(offset + a as i32, top, offset + b as i32, bottom);
                    mask &= u128::MAX.checked_shl(b).unwrap_or(0);
                }
            }
            first = end;
        }
        top = bottom;
    }
}

/// Mutable framebuffer target for [`render_frame`] (frozen seam shape).
pub struct FrameTarget<'b> {
    pub buffer: &'b mut [u32],
    pub width: u32,
    pub height: u32,
}

/// Render the record-driven paint plan into a CPU framebuffer.
///
/// Painter order is `collect_paint_plan_for(output)` ascending; empty `damage`
/// means a full-frame pass exactly like the legacy kernels.
pub fn render_frame(
    world: &RenderWorld,
    textures: &TexturePixelMirror,
    target: &mut FrameTarget<'_>,
    view: &nexa_render_core::ViewData,
    damage: &[DamageRect],
    output: nexa_render_core::RenderOutputId,
) {
    // Compatibility entry for standalone callers. Window renderers own
    // separate caches to avoid churn when their worlds alternate.
    thread_local! {
        static TEXT: std::cell::RefCell<PreparedText> = Default::default();
    }
    TEXT.with_borrow_mut(|text| {
        render_frame_cached(world, textures, target, view, damage, output, text);
    });
}

/// Retained variant of [`render_frame`] with explicit per-renderer storage.
pub fn render_frame_cached(
    world: &RenderWorld,
    textures: &TexturePixelMirror,
    target: &mut FrameTarget<'_>,
    view: &nexa_render_core::ViewData,
    damage: &[DamageRect],
    output: nexa_render_core::RenderOutputId,
    text: &mut PreparedText,
) {
    render_frame_with_background(world, textures, target, view, damage, output, text, None);
}

/// Clear the same disjoint damage pieces used by the paint walk.
pub fn render_frame_with_background(
    world: &RenderWorld,
    textures: &TexturePixelMirror,
    target: &mut FrameTarget<'_>,
    view: &nexa_render_core::ViewData,
    damage: &[DamageRect],
    output: nexa_render_core::RenderOutputId,
    text: &mut PreparedText,
    background: Option<u32>,
) {
    let Some(len) = (target.width as usize).checked_mul(target.height as usize) else {
        return;
    };
    if len == 0 || target.buffer.len() < len {
        return;
    }
    text.prepare(world, output);
    // Legacy CPU kernels had no view transform; the parameter is reserved by
    // the frozen seam for future backends.
    let _ = view;
    let mut cache = FrameDamage::new();
    if let Some(color) = background {
        let (w, h) = (target.width, target.height);
        let mut clear = |r: DamageRect| {
            let start = r.y as usize * w as usize + r.x as usize;
            if r.w == w {
                target.buffer[start..start + r.h as usize * w as usize].fill(color);
            } else {
                for y in 0..r.h as usize {
                    let row = start + y * w as usize;
                    target.buffer[row..row + r.w as usize].fill(color);
                }
            }
        };
        if damage.is_empty() {
            target.buffer[..len].fill(color);
        } else if let Some(pieces) = cache.resolve(damage, w, h) {
            for &piece in pieces {
                clear(piece);
            }
        } else {
            DamageRect::stream_union(damage, DamageRect::new(0, 0, w, h), clear);
        }
    }

    let active = !world.texts.is_empty() || world.panels.len() > 1;
    let width = target.width as usize;
    let rows = if active { (LinearBand::CAPACITY / width).max(1) as u32 } else { target.height };
    let mut band = std::mem::take(&mut text.band);
    let (mut top, mut end) = (0, target.height);
    if !damage.is_empty() {
        top = target.height;
        end = 0;
        for d in damage {
            top = top.min(d.y.max(0) as u32);
            end = end.max((d.y.saturating_add_unsigned(d.h).max(0) as u32).min(target.height));
        }
    }
    // One bit per painter entry per band. Index in persistent painter order
    // once, including overhanging ink, rather than replaying all glyph lists.
    use nexa_render_core::DrawKind;
    let words = world.paint_index.len().div_ceil(64);
    let count = target.height.div_ceil(rows) as usize;
    let mut masks = std::mem::take(&mut text.band_masks);
    let multi = end.saturating_sub(top) > rows;
    if count > 1 {
        masks.resize(words * count, 0);
    }
    if multi {
        masks.fill(0);
        for (i, draw) in world.paint_index.iter().enumerate() {
            let Some(node) = world.nodes.get(draw.node) else { continue };
            if !node.visible || !node.output.targets(output) { continue; }
            let (lo, hi) = if draw.kind == DrawKind::Text {
                let Some(ink) = text.ink_bounds(draw.node) else { continue };
                (ink.y.max(0) as u32, ink.y.saturating_add_unsigned(ink.h).max(0) as u32)
            } else {
                (node.y.floor() as u32, (f64::from(node.y) + f64::from(node.h)).ceil() as u32)
            };
            let start = lo.saturating_sub(top) / rows;
            let stop = hi.min(end).saturating_sub(top).div_ceil(rows);
            for b in start..stop {
                masks[b as usize * words + i / 64] |= 1 << (i % 64);
            }
        }
    }
    let mut offset = 0;
    while top < end {
        let bottom = top.saturating_add(rows).min(end);
        let slice = if multi { &masks[offset..offset + words] } else { &[] };
        offset += words;
        if multi && (slice.iter().all(|&v| v == 0) || (!damage.is_empty()
            && !damage.iter().any(|d| d.intersects(&DamageRect::new(0, top as i32, target.width, bottom - top))))) {
            top = bottom;
            continue;
        }
        band.begin(width, top, bottom, active);
        if multi {
            let slots = slice.iter().enumerate().flat_map(|(k, &word)| {
                let mut bits = word;
                std::iter::from_fn(move || {
                    if bits == 0 { return None; }
                    let index = k * 64 + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    Some(world.paint_index[index])
                })
            }).filter_map(|draw| {
                let id = draw.node;
                Some(match draw.kind {
                    DrawKind::Panel => PaintSlot::Panel(world.panels.get(id)?, id),
                    DrawKind::Image => PaintSlot::Image(world.images.get(id)?, id),
                    DrawKind::Text => PaintSlot::Text(world.texts.get(id)?, id),
                })
            });
            paint_band(world, textures, target, damage, slots, text, &mut cache, &mut band);
        } else {
            paint_band(world, textures, target, damage, world.iter_paint_plan_for(output),
                       text, &mut cache, &mut band);
        }
        band.finish(target.buffer, width);
        top = bottom;
    }
    text.band = band;
    text.band_masks = masks;
}

fn paint_band<'a>(
    world: &RenderWorld, textures: &TexturePixelMirror, target: &mut FrameTarget<'_>,
    damage: &[DamageRect], slots: impl Iterator<Item = PaintSlot<'a>>,
    text: &PreparedText, cache: &mut FrameDamage, band: &mut LinearBand,
) {
    // R4C-A2 1b ABI amendment: render-time output selection — the walk only
    // visits nodes whose OutputSelector targets this frame's output.
    for slot in slots {
        match slot {
            PaintSlot::Panel(instance, node_id) => {
                let Some(record) = world.nodes.get(node_id) else {
                    continue;
                };
                // Entity-level damage culling, floor/ceil conservative —
                // verbatim legacy semantics (all classes of one node share the
                // record, so they cull together like the legacy entity walk).
                if !damage.is_empty()
                    && !entity_intersects_damage(record.x, record.y, record.w, record.h, damage)
                {
                    continue;
                }
                draw_panel_cached(
                    target.buffer,
                    target.width,
                    target.height,
                    record.x,
                    record.y,
                    record.w,
                    record.h,
                    &instance.style,
                    damage,
                    cache,
                    band,
                );
            }
            PaintSlot::Image(instance, node_id) => {
                let Some(record) = world.nodes.get(node_id) else {
                    continue;
                };
                if record.w == 0 || record.h == 0 {
                    continue;
                }
                let Some((pixels, meta)) = textures.resolve(instance.texture) else {
                    // Unknown/dead texture generation: skip the draw
                    // (diagnostic counting left to the mirror's own counter).
                    continue;
                };
                // GPU parity (`nexa-render-wgpu/src/rhi.rs` PaintSlot::Image):
                // aspect-preserving fit of the source into the node's w×h,
                // centered, then a scaled draw. The previous 1:1 blit at the
                // node origin ignored `record.w/h`, so zoom/pan changed the
                // node geometry while pixels stayed native-sized — the image
                // could not fit the viewport on the CPU route.
                let (dw, dh) = fit_aspect(meta.width, meta.height, record.w, record.h);
                let rx = (f64::from(record.x) + f64::from(record.w - dw) * 0.5).round() as i64;
                let ry = (f64::from(record.y) + f64::from(record.h - dh) * 0.5).round() as i64;
                if rx >= i64::from(target.width) || ry >= i64::from(target.height) {
                    continue;
                }
                let left = rx.max(0);
                let top = ry.max(i64::from(band.top));
                let right = (rx + i64::from(dw)).min(i64::from(target.width));
                let bottom = (ry + i64::from(dh)).min(i64::from(band.bottom));
                if left >= right || top >= bottom {
                    continue;
                }
                let fitted = DamageRect::new(left as i32, top as i32, (right-left) as u32, (bottom-top) as u32);
                let covered = if damage.is_empty() {
                    true
                } else {
                    let Some(d) = damage.iter().find(|d| d.intersects(&fitted)) else {
                        continue;
                    };
                    i64::from(d.x) <= left && i64::from(d.y) <= top
                        && i64::from(d.x) + i64::from(d.w) >= right
                        && i64::from(d.y) + i64::from(d.h) >= bottom
                };
                let mut blit = |clips: &[DamageRect]| blit_sprite_bytes_scaled(
                    target.buffer,
                    target.width,
                    target.height,
                    rx,
                    ry,
                    pixels,
                    meta.width,
                    meta.height,
                    dw,
                    dh,
                    meta.opaque,
                    clips,
                    band,
                );
                if covered {
                    blit(&[]);
                } else if damage.len() == 1 {
                    blit(damage);
                } else if let Some(pieces) = cache.resolve(damage, target.width, target.height) {
                    for piece in pieces {
                        blit(std::slice::from_ref(piece));
                    }
                } else {
                    DamageRect::stream_union(damage, fitted, |r| blit(std::slice::from_ref(&r)));
                }
            }
            PaintSlot::Text(_, node_id) => {
                let Some(rect) = text.visible(node_id, damage) else {
                    continue;
                };
                // Glyphs may extend outside the nominal alignment box.
                let (clips, partitioned) = if damage.len() <= 1 {
                    (damage, true)
                } else {
                    match cache.resolve(damage, target.width, target.height) {
                        Some([]) => continue,
                        Some(pieces) => (pieces, true),
                        None => (damage, false),
                    }
                };
                rect.draw_softbuffer_with_size_and_dirty_rects(
                    target.buffer,
                    target.width,
                    target.height,
                    clips,
                    partitioned,
                    band,
                );
            }
        }
    }
}

/// Conservative integer bounds without subtracting signed endpoints.
fn entity_intersects_damage(x: f32, y: f32, w: u32, h: u32, damage: &[DamageRect]) -> bool {
    let x0 = x.floor() as i32;
    let y0 = y.floor() as i32;
    let eb = DamageRect::new(
        x0, y0, w.saturating_add(u32::from(x.fract() != 0.0)),
        h.saturating_add(u32::from(y.fract() != 0.0)),
    );
    damage.iter().any(|dr| dr.intersects(&eb))
}

#[cfg(test)]
mod tests {
    use super::{FrameTarget, blend_bgra_word, blit_sprite, render_frame};
    use crate::mirror::TexturePixelMirror;
    use nexa_render_core::{
        Bounds, DamageRect, ImageInstance, OutputSelector, PaintKey, PanelInstance, PanelStyle,
        RenderDelta, RenderWorld, SpatialRecord, TextAlign, TextStyle, TextureEvent, TextureFormat,
        TextureMeta, VisualState,
    };
    use std::sync::Arc;

    #[test]
    fn inset_preserves_half_steps_and_large_radius_units() {
        for (x,y,size,radius,index,expected) in [
            ((-0.03125f32).next_up(),0.,8,0.,30,0),
            (-9827866.,-9827866.,134217728,33554432.,0,0x747474),
        ] {
            let style = PanelStyle {
                radius, top_color: [0.; 4], bottom_color: [0.; 4],
                state: VisualState::Unfocused, border_top_sides: Some([1.;4]), border_bottom: None,
            };
            let mut pixels = [0; 64];
            super::draw_panel(&mut pixels, 8, 8, x, y, size, size, &style, &[]);
            assert_eq!(pixels[index], expected);
        }
    }

    #[test]
    fn fractional_strokes_resolve_as_one_layer() {
        let mut style = PanelStyle {
            radius: 3., top_color: [0., 0., 1., 0.5], bottom_color: [1., 1., 0., 0.25],
            state: VisualState::Disabled, border_top_sides: Some([1., 0., 0., 0.5]),
            border_bottom: Some([0., 1., 0., 0.75]),
        };
        let mut pixels = [0; 81];
        super::draw_panel(&mut pixels, 9, 9, 0.25, 0.25, 8, 8, &style, &[]);
        // test_visual_contract.panel + display: 256 independent sample decisions.
        for (x, y, expected) in [
            (0,0,[0,0,0]), (1,0,[87,0,0]), (2,1,[148,83,109]), (0,3,[165,0,0]),
            (1,3,[128,86,96]), (3,3,[80,80,97]), (0,7,[28,0,0]), (1,7,[99,149,0]),
            (2,7,[84,200,22]), (3,7,[54,203,36]), (4,8,[0,120,0]),
        ] {
            let [_, r, g, b] = pixels[9*y+x].to_be_bytes();
            assert!([r,g,b].into_iter().zip(expected).all(|(a,b)| a.abs_diff(b) <= 1),
                    "({x},{y}) got {r},{g},{b}");
        }
        for radius in [-1., 0.] {
            style.radius = radius;
            style.top_color = [1.; 4];
            style.bottom_color = [1.; 4];
            style.state = VisualState::Unfocused;
            style.border_top_sides = Some([1., 0., 0., 0.]);
            style.border_bottom = None;
            pixels.fill(0);
            super::draw_panel(&mut pixels, 9, 9, 0., 0., 8, 8, &style, &[DamageRect::new(0,0,8,8); 2]);
            assert_eq!(pixels[27], 0);
            assert_eq!(pixels[63], if radius < 0. { 0xffffff } else { 0xf5f5f5 });
        }
    }

    #[test]
    fn hard_panel_center_bounds_and_wide_trailing_edge() {
        assert_eq!(
            super::large_corner_coverage(16777216.0, 75497472.0, 83886080, 83886080, 41943040.0).0,
            96.0 / 256.0
        );
        let mut style = PanelStyle {
            radius: -1.0,
            top_color: [1.0; 4],
            bottom_color: [1.0; 4],
            state: VisualState::Unfocused,
            border_top_sides: None,
            border_bottom: None,
        };
        for (origin, index) in [(0.0, 0), (0.5, 0), (0.5_f32.next_up(), 4), (1.75, 8)] {
            let mut expected = [0; 9];
            expected[index] = 0xffffff;
            let clip = DamageRect::new(index as i32 % 3, index as i32 / 3, 1, 1);
            for clips in [&[][..], &[clip, clip][..]] {
                let mut pixels = [0; 9];
                super::draw_panel(&mut pixels, 3, 3, origin, origin, 1, 1, &style, clips);
                assert_eq!(pixels, expected);
            }
        }
        for radius in [-1.0, 0.0] {
            style.radius = radius;
            let mut pixels = [0; 2];
            super::draw_panel(&mut pixels, 2, 1, -16777216.0, 0.0, 16777217, 1, &style, &[]);
            assert_eq!(pixels, [0xffffff, 0]);
        }
    }

    #[test]
    fn borderless_panel_coverage_and_clipping() {
        let render_style = |x, w, radius, damage: &[DamageRect], sides, lower| {
            let mut pixels = [0u32; 12 * 8];
            let style = PanelStyle {
                radius,
                top_color: [1.0; 4],
                bottom_color: [1.0; 4],
                state: VisualState::Unfocused,
                border_top_sides: sides,
                border_bottom: lower,
            };
            super::draw_panel(&mut pixels, 12, 8, x, 0.0, w, 8, &style, damage);
            pixels
        };
        let render = |x, w, r, damage: &[DamageRect]| render_style(x, w, r, damage, None, None);
        for width in [1, 2, 8] {
            let pixels = render(1.0, width, 0.0, &[]);
            for row in pixels.chunks_exact(12) {
                for (x, pixel) in row.iter().enumerate() {
                    assert_eq!(*pixel != 0, (1..=width as usize).contains(&x));
                }
            }
        }
        let fractional = render(1.25, 8, 0.0, &[]);
        assert_eq!(fractional[3 * 12 + 1], 0xe1e1e1);
        assert_eq!(fractional[3 * 12 + 9], 0x898989);
        let clips = [DamageRect::new(0, 0, 5, 8), DamageRect::new(5, 0, 7, 8)];
        assert_eq!(render(1.25, 8, 0.0, &clips), fractional);
        let overlap = [
            DamageRect::new(0, 0, 5, 8),
            DamageRect::new(1, 0, 7, 8),
            DamageRect::new(3, 0, 9, 8),
        ];
        assert_eq!(render(1.25, 8, 0.0, &overlap), fractional);
        let partial = render(1.25, 8, 0.0, &[DamageRect::new(1, 3, 1, 1); 2]);
        assert_eq!(partial[37], fractional[37]);
        assert_eq!(partial.iter().filter(|&&p| p != 0).count(), 1);
        for (sides, lower) in [(Some([0.0; 4]), None), (None, Some([0.0; 4]))] {
            assert_eq!(
                render_style(1.0, 8, 100.0, &[], sides, lower),
                render_style(1.0, 8, 4.0, &[], sides, lower)
            );
        }
        let clamped = render(1.0, 8, 100.0, &[]);
        assert_eq!(clamped, render(1.0, 8, 4.0, &[]));
        assert_eq!(clamped[1], 0);
        assert_eq!(clamped[3 * 12 + 4], 0xffffff);
        for (origin, expected) in [((-0.03125_f32).next_up(), 255), ((-0.03125_f32).next_down(), 248)] {
            assert_eq!(render(origin, 8, 0.0, &[])[3 * 12 + 7] & 255, expected);
            // A one-row panel keeps the sample out of the bottom shadow
            // band, so this measures coverage rather than chrome.
            let mut pixels = [0; 8];
            let style = PanelStyle {
                radius: 0.0,
                top_color: [1.0; 4],
                bottom_color: [1.0; 4],
                state: VisualState::Unfocused,
                border_top_sides: None,
                border_bottom: None,
            };
            super::draw_panel(&mut pixels, 8, 1, 0.0, origin, 8, 1, &style, &[]);
            assert_eq!(pixels[3] & 255, expected);
        }
        assert!(super::entity_intersects_damage(
            -1024.0, 0.0, 1 << 31, 8, &[DamageRect::new(0, 0, 1, 1)]
        ));
        let quadrant = super::panel_edge_coverage(0.0, 0.0, 2.0, 2.0, 1.0);
        assert!((quadrant - std::f32::consts::FRAC_PI_4).abs() < 0.01);
    }

    #[test]
    fn wide_panel_survives_damage_culling_and_fractional_threshold() {
        let mut world = RenderWorld::new();
        let mut delta = RenderDelta::default();
        let id = world.nodes.create(spatial_record(0.03126, 0.0, 1024, 8));
        delta.nodes_created.push((id, *world.nodes.get(id).unwrap()));
        delta.panels_set.push((id, PanelInstance {
            style: PanelStyle {
                radius: 0.0,
                top_color: [1.0; 4],
                bottom_color: [1.0; 4],
                state: VisualState::Unfocused,
                border_top_sides: None,
                border_bottom: None,
            },
            paint_key: PaintKey { order: 0, layer: 0 },
        }));
        world.apply_delta(&delta);
        let mirror = TexturePixelMirror::new();
        let draw = |damage: &[DamageRect]| {
            let mut buf = vec![0; 1026 * 8];
            render_world(&world, &mirror, &mut buf, 1026, 8, damage);
            buf
        };
        let full = draw(&[]);
        assert_eq!(full[3 * 1026 + 1024], 0x474747);
        assert_eq!(draw(&[DamageRect::new(0, 0, u32::MAX, 8); 256]), full);
        let split = [DamageRect::new(0, 0, 512, 8), DamageRect::new(511, 0, 515, 8)];
        assert_eq!(draw(&split), full);
        let stripes: [DamageRect; 256] =
            std::array::from_fn(|i| DamageRect::new(i as i32 * 4, 0, 2, 8));
        let partial = draw(&stripes);
        for (i, &value) in partial.iter().enumerate() {
            let x = i % 1026;
            assert_eq!(value, if x < 1024 && x % 4 < 2 { full[i] } else { 0 });
        }
    }

    #[test]
    fn large_panel_glow_uses_inward_pixel_center_distance() {
        for (x, y, w, h, radius, index, expected) in [
            (0., -33554432., 33554432, 67108864, 16777216., 0, 140),
            (0., -67108864., 10, 67108865, 0., 4, 140),
            (-16777218., -75497472., 83886080, 83886080, 41943040., 0, 111),
        ] {
            let mut pixels = [0; 10];
            let style = PanelStyle {
                radius, top_color: [0., 0., 0., 1.], bottom_color: [0., 0., 0., 1.],
                state: VisualState::Unfocused, border_top_sides: None, border_bottom: None,
            };
            super::draw_panel(&mut pixels, 10, 1, x, y, w, h, &style, &[]);
            assert!((pixels[index] & 255).abs_diff(expected) <= 1);
        }
    }

    #[test]
    fn borderless_linear_state_gradient_and_chrome_match_reference() {
        let mut pixels = [0u32; 40 * 40];
        let mut style = PanelStyle {
            radius: 8., top_color: [0.5, 0.5, 0.5, 1.], bottom_color: [0.5, 0.5, 0.5, 1.],
            state: VisualState::Unfocused, border_top_sides: None, border_bottom: None,
        };
        for (state, gray) in [
            (VisualState::Unfocused, 188), (VisualState::Hovered, 196),
            (VisualState::Pressed, 174), (VisualState::Disabled, 137),
        ] {
            style.state = state;
            super::draw_panel(&mut pixels, 40, 40, 0., 0., 40, 40, &style, &[]);
            assert_eq!(pixels[820], gray * 0x010101);
        }
        pixels.fill(0);
        style.state = VisualState::Unfocused;
        style.radius = 0.;
        style.top_color = [1., 0., 0., 1.];
        style.bottom_color = [0., 0., 1., 0.];
        super::draw_panel(&mut pixels, 40, 40, 0., 0., 40, 40, &style, &[]);
        // Independent scalar test_visual_contract.panel at pixel centers.
        for (y, rgb) in [(0, [253, 188, 189]), (4, [232, 115, 137]), (10, [195, 0, 122]),
                         (20, [134, 0, 137]), (29, [74, 0, 122]), (39, [11, 11, 27])] {
            let [_, r, g, b] = pixels[y * 40 + 20].to_be_bytes();
            assert!([r, g, b].into_iter().zip(rgb).all(|(a, e)| a.abs_diff(e) <= 1));
        }
    }

    #[test]
    fn panel_edge_tables_match_srgb_transfer() {
        for (byte, &linear) in super::DECODE.iter().enumerate() {
            let c = byte as f64 / 255.0;
            let expected = if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            };
            assert_eq!(linear, expected as f32);
        }
        for (index, &byte) in super::ENCODE.iter().enumerate() {
            let c = index as f64 / 4096.0;
            let expected = if c <= 0.0031308 {
                12.92 * c
            } else {
                1.055 * c.powf(1.0 / 2.4) - 0.055
            };
            assert_eq!(byte, (expected * 255.0).round() as u8);
        }
    }

    #[test]
    fn panel_edges_match_subpixel_grid() {
        for (w, h, r) in [(1.0_f32, 1.0_f32, 0.5_f32), (7.0, 5.0, 2.5), (11.0, 9.0, 3.0)] {
            for offset in [0.0, 0.03125, 0.25, 0.5, 0.875] {
                for y in 0..=h as i32 {
                    for x in 0..=w as i32 {
                        let u = x as f32 - offset;
                        let v = y as f32 - 0.25;
                        let mut hits = 0;
                        for j in 0..16 {
                            for i in 0..16 {
                                let a = u + (i as f32 + 0.5) / 16.0;
                                let b = v + (j as f32 + 0.5) / 16.0;
                                let dx = a - a.clamp(r, w - r);
                                let dy = b - b.clamp(r, h - r);
                                if a >= 0.0 && a < w && b >= 0.0 && b < h
                                    && dx * dx + dy * dy <= r * r
                                {
                                    hits += 1;
                                }
                            }
                        }
                        let coverage = super::panel_edge_coverage(-u, -v, w - u, h - v, r);
                        assert!((coverage - hits as f32 / 256.0).abs() <= 1.0 / 16.0);
                    }
                }
            }
        }
    }

    fn fnv1a(buf: &[u32]) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        for &w in buf {
            h ^= w as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    }

    #[test]
    fn blit_sprite_rejects_inconsistent_pixel_storage() {
        let mut dst = vec![0u32; 16];
        blit_sprite(&mut dst, 4, 4, 0, 0, &[0xFFFF0000], 2, 2, false, &[]);
        assert!(dst.iter().all(|&pixel| pixel == 0));

        let mut short_dst = vec![0u32; 3];
        blit_sprite(
            &mut short_dst,
            4,
            4,
            0,
            0,
            &[0xFFFF0000; 4],
            2,
            2,
            false,
            &[],
        );
        assert!(short_dst.iter().all(|&pixel| pixel == 0));
    }

    /// R5 regression: a texture LARGER than the framebuffer must be clipped,
    /// never overrun. Covers the live neutral CPU image path (ImageInstance ->
    /// blit_sprite_bytes -> blit_sprite_bytes_rect) with a 512x512 source into
    /// a 32x30 surface, plus an oversized node record.
    #[test]
    fn oversized_texture_into_small_framebuffer_clips_without_overrun() {
        for (node_x, node_y, node_w, node_h) in [
            (0.0f32, 0.0f32, 512u32, 512u32),
            (-300.0, -300.0, 512, 512),
            (-2000.0, 5.0, 512, 512),
        ] {
            let mut world = RenderWorld::new();
            let mut mirror = TexturePixelMirror::new();
            let mut delta = RenderDelta::default();

            let node = world
                .nodes
                .create(spatial_record(node_x, node_y, node_w, node_h));
            delta
                .nodes_created
                .push((node, *world.nodes.get(node).unwrap()));
            let pixels: Vec<u32> = (0..512 * 512)
                .map(|i| 0xFF000000 | (i as u32 & 0xFFFFFF))
                .collect();
            let handle = upload_image(&mut delta, &mut world, pixels, 512, 512, true);
            delta.images_set.push((
                node,
                ImageInstance {
                    texture: handle,
                    resampling: Default::default(),
                    paint_key: PaintKey {
                        order: node.index as u64 * 4 + 1,
                        layer: 0,
                    },
                },
            ));
            world.apply_delta(&delta);
            mirror.apply(&delta.textures);

            let (w, h) = (32u32, 30u32);
            let mut buffer = vec![0u32; (w * h) as usize];
            render_world(&world, &mirror, &mut buffer, w, h, &[]);
            // No panic/OOB; every in-bounds pixel the blit touched is opaque.
            assert!(
                buffer.iter().all(|&p| p == 0 || (p >> 24) == 0xFF),
                "blit produced non-opaque garbage at node ({node_x},{node_y})"
            );
        }
    }

    #[test]
    fn opaque_blit_copies_rows() {
        let mut dst = vec![0u32; 16];
        let src = [0xFF112233, 0xFF445566, 0xFF778899, 0xFFAABBCC];
        blit_sprite(&mut dst, 4, 4, 1, 1, &src, 2, 2, true, &[]);
        assert_eq!(dst[5], src[0]);
        assert_eq!(dst[6], src[1]);
        assert_eq!(dst[9], src[2]);
        assert_eq!(dst[10], src[3]);
    }

    /// R5 zoom-fit regression: the CPU Image arm must FIT the source into the
    /// node's w×h (aspect-preserving, centered) like the GPU, not blit 1:1 at
    /// the node origin. A 4x4 source into an 8x8 node must therefore cover a
    /// centered 8x8 fit (square source → full node), not just 4x4 at origin.
    #[test]
    fn scaled_image_blit_fits_source_into_node_extent() {
        let mut world = RenderWorld::new();
        let mut mirror = TexturePixelMirror::new();
        let mut delta = RenderDelta::default();

        let node = world.nodes.create(spatial_record(0.0, 0.0, 8, 8));
        delta
            .nodes_created
            .push((node, *world.nodes.get(node).unwrap()));
        let handle = upload_image(&mut delta, &mut world, vec![0xFF00FF00; 16], 4, 4, true);
        delta.images_set.push((
            node,
            ImageInstance {
                texture: handle,
                resampling: Default::default(),
                paint_key: PaintKey {
                    order: node.index as u64 * 4 + 1,
                    layer: 0,
                },
            },
        ));
        world.apply_delta(&delta);
        mirror.apply(&delta.textures);

        let (w, h) = (8u32, 8u32);
        let mut buffer = vec![0u32; (w * h) as usize];
        render_world(&world, &mirror, &mut buffer, w, h, &[]);
        // The far corner (7,7) is only painted when the source is scaled to
        // the node extent; the pre-fix 1:1 blit would leave it at 0.
        assert_eq!(
            buffer[(7 * 8 + 7) as usize],
            0xFF00FF00,
            "source was not scaled to the node extent (1:1 blit regression)"
        );
    }

    /// R5 zoom-fit regression: a wide source into a square node keeps aspect
    /// and centers (letterbox bars at top/bottom stay clear).
    #[test]
    fn scaled_image_blit_preserves_aspect_and_centers() {
        let mut world = RenderWorld::new();
        let mut mirror = TexturePixelMirror::new();
        let mut delta = RenderDelta::default();

        let node = world.nodes.create(spatial_record(0.0, 0.0, 8, 8));
        delta
            .nodes_created
            .push((node, *world.nodes.get(node).unwrap()));
        // 8x4 source → fit into 8x8 node = 8x4, centered at y=2..6.
        let handle = upload_image(&mut delta, &mut world, vec![0xFFFF0000; 32], 8, 4, true);
        delta.images_set.push((
            node,
            ImageInstance {
                texture: handle,
                resampling: Default::default(),
                paint_key: PaintKey {
                    order: node.index as u64 * 4 + 1,
                    layer: 0,
                },
            },
        ));
        world.apply_delta(&delta);
        mirror.apply(&delta.textures);

        let (w, h) = (8u32, 8u32);
        let mut buffer = vec![0u32; (w * h) as usize];
        render_world(&world, &mirror, &mut buffer, w, h, &[]);
        assert_eq!(
            buffer[(2 * 8 + 3) as usize],
            0xFFFF0000,
            "centered band painted"
        );
        assert_eq!(
            buffer[3], 0, "top letterbox bar stays clear"
        );
        assert_eq!(
            buffer[(7 * 8 + 3) as usize],
            0,
            "bottom letterbox bar stays clear"
        );
    }

    #[test]
    fn semi_transparent_blit_with_dirty_rect_clips_to_damaged_area() {
        let mut dst = vec![0xFF101010; 16]; // 4x4 background
        // 2x2 sprite with 50% alpha white (0x80FFFFFF)
        let src = [0x80FFFFFF; 4];
        // Damage only covers (1, 1, 1, 1) -> pixel index (1, 1) = 5
        let dirty = [DamageRect::new(1, 1, 1, 1)];
        blit_sprite(&mut dst, 4, 4, 1, 1, &src, 2, 2, false, &dirty);

        // Pixel (1, 1) (index 5) was in dirty rect -> blended
        assert_ne!(dst[5], 0xFF101010);
        // Pixels (2, 1) (index 6), (1, 2) (index 9), (2, 2) (index 10) were OUTSIDE dirty rect -> untouched!
        assert_eq!(dst[6], 0xFF101010);
        assert_eq!(dst[9], 0xFF101010);
        assert_eq!(dst[10], 0xFF101010);
    }

    /// Parity oracle for the byte-source twin: the mirror-path blit must be
    /// pixel-identical to the word-path blit for the same BGRA words, across
    /// the alpha edge cases (0, partial, 254, 255).
    #[test]
    fn byte_source_blit_matches_word_source_blit_exactly() {
        let words: [u32; 8] = [
            0x00000000, 0x00FFFFFF, 0x80FFFFFF, 0xFFFFFFFF, 0x7F807060, 0x01020304, 0xFEFEFEFE,
            0xFF112233,
        ];
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();

        let mut via_words = vec![0xFF101010u32; 32];
        blit_sprite(&mut via_words, 8, 4, 1, 1, &words, 4, 2, false, &[]);
        let mut via_bytes = vec![0xFF101010u32; 32];
        super::blit_sprite_bytes(&mut via_bytes, 8, 4, 1, 1, &bytes, 4, 2, false, &[]);
        assert_eq!(via_words, via_bytes);

        // Same parity under damage clipping.
        let dirty = [DamageRect::new(2, 1, 3, 2)];
        let mut via_words_d = vec![0xFF101010u32; 32];
        blit_sprite(&mut via_words_d, 8, 4, 1, 1, &words, 4, 2, false, &dirty);
        let mut via_bytes_d = vec![0xFF101010u32; 32];
        super::blit_sprite_bytes(&mut via_bytes_d, 8, 4, 1, 1, &bytes, 4, 2, false, &dirty);
        assert_eq!(via_words_d, via_bytes_d);
        assert_ne!(
            via_words_d,
            vec![0xFF101010u32; 32],
            "damage case drew something"
        );

        // Opaque path parity too.
        let mut via_words_o = vec![0xFF101010u32; 32];
        blit_sprite(&mut via_words_o, 8, 4, 1, 1, &words, 4, 2, true, &[]);
        let mut via_bytes_o = vec![0xFF101010u32; 32];
        super::blit_sprite_bytes(&mut via_bytes_o, 8, 4, 1, 1, &bytes, 4, 2, true, &[]);
        assert_eq!(via_words_o, via_bytes_o);
    }

    #[test]
    fn blend_matches_legacy_formula_on_all_alpha_edges() {
        // Locks blend_bgra_word against the literal legacy expression.
        let legacy = |d: u32, s: u32| -> u32 {
            let alpha = (s >> 24) & 0xFF;
            if alpha == 255 {
                s
            } else if alpha > 0 {
                let db = d & 0xFF;
                let dg = (d >> 8) & 0xFF;
                let dr = (d >> 16) & 0xFF;
                let sb = s & 0xFF;
                let sg = (s >> 8) & 0xFF;
                let sr = (s >> 16) & 0xFF;
                let a = alpha as u32;
                let inv_a = 255 - a;
                let r = (sr * a + dr * inv_a) / 255;
                let g = (sg * a + dg * inv_a) / 255;
                let b = (sb * a + db * inv_a) / 255;
                0xFF000000 | (r << 16) | (g << 8) | b
            } else {
                d
            }
        };
        let samples = [
            (0xFF101010u32, 0x80FFFFFFu32),
            (0xFF101010, 0x00000000),
            (0xFF101010, 0xFFFFFFFF),
            (0x12345678, 0x01FEDCBA),
            (0xFFFFFFFE, 0xFE000000),
            (0x00000000, 0xFF8040C0),
        ];
        for &(d, s) in &samples {
            assert_eq!(
                blend_bgra_word(d, s),
                legacy(d, s),
                "d={d:#010x} s={s:#010x}"
            );
        }
    }

    fn spatial_record(x: f32, y: f32, w: u32, h: u32) -> SpatialRecord {
        SpatialRecord {
            x,
            y,
            w,
            h,
            bounds: Bounds {
                min_x: x,
                min_y: y,
                max_x: x + w as f32,
                max_y: y + h as f32,
            },
            visible: true,
            spawn_order: 0,
            output: OutputSelector::All,
        }
    }

    fn upload_image(
        delta: &mut RenderDelta,
        world: &mut RenderWorld,
        words: Vec<u32>,
        width: u32,
        height: u32,
        opaque: bool,
    ) -> nexa_render_core::TextureHandle {
        let meta = TextureMeta {
            format: TextureFormat::Bgra8UnormSrgb,
            width,
            height,
            opaque,
        };
        let handle = world.create_texture(meta);
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        delta.textures.push(TextureEvent::Upload {
            texture: handle,
            format: meta.format,
            width,
            height,
            opaque,
            data: Arc::new(bytes),
        });
        handle
    }

    fn render_world(
        world: &RenderWorld,
        mirror: &TexturePixelMirror,
        buffer: &mut [u32],
        width: u32,
        height: u32,
        damage: &[DamageRect],
    ) {
        render_frame(
            world,
            mirror,
            &mut FrameTarget {
                buffer,
                width,
                height,
            },
            &nexa_render_core::ViewData {
                origin: [0.0; 2],
                size: [width as f32, height as f32],
            },
            damage,
            // CPU tests render the unfiltered pre-amendment default output.
            nexa_render_core::RenderOutputId::PRIMARY,
        );
    }

    #[test]
    fn clear_dirty_rect_clips_and_preserves_undamaged_pixels() {
        let mut buffer = vec![1_u32; 4 * 3];
        super::render_frame_with_background(
            &RenderWorld::new(), &TexturePixelMirror::new(),
            &mut FrameTarget { buffer: &mut buffer, width: 4, height: 3 },
            &nexa_render_core::ViewData { origin: [0.; 2], size: [4., 3.] },
            &[DamageRect::new(-1, 1, 3, 2); 256],
            nexa_render_core::RenderOutputId::PRIMARY, &mut super::PreparedText::default(), Some(9),
        );
        assert_eq!(buffer, vec![1, 1, 1, 1, 9, 9, 1, 1, 9, 9, 1, 1]);
        super::render_frame_with_background(
            &RenderWorld::new(), &TexturePixelMirror::new(),
            &mut FrameTarget { buffer: &mut buffer[..8], width: 4, height: 3 },
            &nexa_render_core::ViewData { origin: [0.; 2], size: [4., 3.] },
            &[DamageRect::new(0, 2, 4, 1)],
            nexa_render_core::RenderOutputId::PRIMARY, &mut super::PreparedText::default(), Some(0),
        );
        assert_eq!(buffer, vec![1, 1, 1, 1, 9, 9, 1, 1, 9, 9, 1, 1]);
    }

    #[test]
    fn huge_fitted_image_matches_masked_full_redraw() {
        let mut world = RenderWorld::new();
        let mut delta = RenderDelta::default();
        let mut mirror = TexturePixelMirror::new();
        let texture = upload_image(&mut delta, &mut world, vec![0x00ff00], 1, 1, true);
        mirror.apply(&delta.textures);
        let id = world.create_node(spatial_record(0.0, 0.0, 1, 1));
        world.set_image(id, ImageInstance {
            texture, resampling: Default::default(), paint_key: PaintKey { order: 0, layer: 0 },
        });
        world.sync_paint_index();
        for (y, w, h, rows) in [
            (-16777216.0, 16777220, 16777219, 3),
            (-16777216.0, 16777219, 16777219, 3),
            (0.0, 1 << 31, 1 << 31, 4),
            (-2147483648.0, u32::MAX, u32::MAX, 4),
            (-2147483904.0, 2147483904, 2147483904, 0),
            (-2147483904.0, 2147483907, 2147483907, 3),
        ] {
            assert!(world.update_node(id, spatial_record(0.0, y, w, h)));
            // The one-pixel horizontal gutter centers at +0.5, rounding to x=1.
            let mut full = [0; 8];
            render_world(&world, &mirror, &mut full, 2, 4, &[]);
            assert_eq!(full.iter().skip(1).step_by(2).filter(|&&p| p == 0xff00).count(), rows);
            let mut partial = [0; 8];
            let damage = [DamageRect::new(0, 0, 2, 1), DamageRect::new(0, 3, 2, 1)];
            render_world(&world, &mirror, &mut partial, 2, 4, &damage);
            full[2..6].fill(0);
            assert_eq!(partial, full);
        }
    }

    #[test]
    fn image_damage_grid_overflow_and_empty_extents() {
        let mut world = RenderWorld::new();
        let mut delta = RenderDelta::default();
        let mut mirror = TexturePixelMirror::new();
        let id = world.nodes.create(spatial_record(0.0, 0.0, 1920, 1080));
        delta.nodes_created.push((id, *world.nodes.get(id).unwrap()));
        let texture = upload_image(&mut delta, &mut world, vec![0x0000ff00; 16 * 9], 16, 9, true);
        delta.images_set.push((id, ImageInstance {
            texture, resampling: Default::default(), paint_key: PaintKey { order: 0, layer: 0 },
        }));
        world.apply_delta(&delta);
        mirror.apply(&delta.textures);
        let mut grid: Vec<_> = (0..32).map(|i| DamageRect::new(2*i+1, 0, 1, 1080)).collect();
        grid.extend((0..32).map(|i| DamageRect::new(0, 2*i+1, 1920, 1)));
        assert!(super::FrameDamage::new().resolve(&grid, 1920, 1080).is_none());
        let mut pixels = vec![0; 1920 * 1080];
        render_world(&world, &mirror, &mut pixels, 1920, 1080, &grid);
        for (i, &pixel) in pixels.iter().enumerate() {
            let hit = |v: usize| v < 64 && v % 2 == 1;
            assert_eq!(pixel, if hit(i % 1920) || hit(i / 1920) { 0xff00 } else { 0 });
        }
        for (w, h) in [(0, 1), (1, 0)] {
            assert!(world.nodes.update(id, spatial_record(0.0, 0.0, w, h)));
            for damage in [&[][..], &[DamageRect::new(0, 0, 1, 1)][..]] {
                let mut pixel = [0];
                render_world(&world, &mirror, &mut pixel, 1, 1, damage);
                assert_eq!(pixel, [0]);
            }
        }
    }

    /// Adapted from renderer.rs `unified_cpu_path_preserves_spawn_order_for_panels`:
    /// spawn-order painting keeps the earlier panel under the later opaque
    /// sprite through the record path.
    #[test]
    fn unified_paint_order_keeps_panel_under_later_opaque_image() {
        let mut world = RenderWorld::new();
        let mut mirror = TexturePixelMirror::new();
        let mut delta = RenderDelta::default();

        let first = world.nodes.create(spatial_record(0.0, 0.0, 4, 4));
        delta
            .nodes_created
            .push((first, *world.nodes.get(first).unwrap()));
        delta.panels_set.push((
            first,
            PanelInstance {
                style: PanelStyle {
                    radius: 0.0,
                    top_color: [1.0, 0.0, 0.0, 1.0],
                    bottom_color: [1.0, 0.0, 0.0, 1.0],
                    state: VisualState::Unfocused,
                    border_top_sides: None,
                    border_bottom: None,
                },
                paint_key: PaintKey {
                    order: first.index as u64 * 4,
                    layer: 0,
                },
            },
        ));

        let second = world.nodes.create(spatial_record(0.0, 0.0, 4, 4));
        delta
            .nodes_created
            .push((second, *world.nodes.get(second).unwrap()));
        let handle = upload_image(&mut delta, &mut world, vec![0x0000FF00; 16], 4, 4, true);
        delta.images_set.push((
            second,
            ImageInstance {
                texture: handle,
                resampling: Default::default(),
                paint_key: PaintKey {
                    order: second.index as u64 * 4 + 1,
                    layer: 0,
                },
            },
        ));

        world.apply_delta(&delta);
        mirror.apply(&delta.textures);

        let mut buffer = vec![0u32; 16];
        render_world(&world, &mirror, &mut buffer, 4, 4, &[]);

        assert_eq!(buffer[5], 0x0000FF00);
        // Reverse the layers. A lower image must not fill the gap between
        // damage clips and erase the retained foreground panel.
        delta.panels_set[0].1.paint_key.order = 99;
        delta.panels_set[0].1.style.radius = -1.0;
        world.apply_delta(&delta);
        render_world(&world, &mirror, &mut buffer, 4, 4, &[]);
        assert_eq!(buffer[5], 0xff0000);
        let expected = buffer.clone();
        let clips = [DamageRect::new(0, 0, 1, 1), DamageRect::new(3, 3, 1, 1)];
        render_world(&world, &mirror, &mut buffer, 4, 4, &clips);
        assert_eq!(buffer, expected);
    }

    /// Adapted from renderer.rs
    /// `fractional_subpixel_entity_intersects_dirty_rect_conservatively`.
    #[test]
    fn fractional_subpixel_entity_intersects_dirty_rect_conservatively() {
        let mut world = RenderWorld::new();
        let mut mirror = TexturePixelMirror::new();
        let mut delta = RenderDelta::default();

        let entity = world.nodes.create(spatial_record(1.8, 2.4, 2, 2));
        delta
            .nodes_created
            .push((entity, *world.nodes.get(entity).unwrap()));
        let handle = upload_image(&mut delta, &mut world, vec![0xFFFFFFFF; 4], 2, 2, true);
        delta.images_set.push((
            entity,
            ImageInstance {
                texture: handle,
                resampling: Default::default(),
                paint_key: PaintKey {
                    order: entity.index as u64 * 4 + 1,
                    layer: 0,
                },
            },
        ));

        world.apply_delta(&delta);
        mirror.apply(&delta.textures);

        let mut buffer = vec![0u32; 64];
        let dirty = [DamageRect::new(2, 2, 1, 1)];
        render_world(&world, &mirror, &mut buffer, 8, 8, &dirty);

        // Position rounded to (2, 2), pixel (2, 2) rendered because it is in dirty rect
        assert_eq!(buffer[2 * 8 + 2], 0xFFFFFFFF);
        // Pixel (3, 3) not rendered because it is outside dirty rect
        assert_eq!(buffer[3 * 8 + 3], 0);
    }

    /// Text slot end-to-end through the plan: content resolves from the run
    /// table, alignment offsets apply, empty content or zero alpha skips.
    #[test]
    fn hard_gradient_and_mask_share_linear_painter_order() {
        let mut world = RenderWorld::new();
        let mirror = TexturePixelMirror::new();
        let run = world.create_text_run(Arc::from("█"));
        let label = world.create_node(spatial_record(0., 0., 64, 56));
        world.set_text(label, nexa_render_core::TextInstance {
            run, style: TextStyle { font_size: 36., color: [255; 4], alignment: TextAlign::Left },
            paint_key: PaintKey { order: 0, layer: 0 },
        });
        let overlay = world.create_node(spatial_record(0., 0., 64, 57));
        world.set_panel(overlay, nexa_render_core::PanelInstance {
            paint_key: PaintKey { order: 1, layer: 0 },
            style: PanelStyle {
                radius: -1., top_color: [0., 0., 0., 0.], bottom_color: [0., 1., 0., 1.],
                state: VisualState::Disabled, border_top_sides: None, border_bottom: None,
            },
        });
        world.sync_paint_index();
        let mut pixels = vec![0; 64 * 57];
        render_world(&world, &mirror, &mut pixels, 64, 57, &[]);
        // At y=28.5, disabled green is 0.25 with opacity 0.5.
        assert_eq!(pixels[28 * 64 + 16], 0xbccfbc);
        assert_eq!(pixels[28 * 64 + 60], 0x006300);
    }

    #[test]
    fn faint_layers_resolve_once_across_band_and_damage_boundaries() {
        let mut world = RenderWorld::new();
        let mirror = TexturePixelMirror::new();
        let run = world.create_text_run(Arc::from("█"));
        for i in 0..4 {
            let id = world.create_node(spatial_record(0., 228., 64, 56));
            world.set_text(id, nexa_render_core::TextInstance {
                run, style: TextStyle { font_size: 36., color: [49, 49, 49, 1], alignment: TextAlign::Left },
                paint_key: PaintKey { order: i, layer: 0 },
            });
        }
        world.sync_paint_index();
        let mut full = vec![0; 1024 * 300];
        render_world(&world, &mirror, &mut full, 1024, 300, &[]);
        let mut partial = vec![0; full.len()];
        let clips = [DamageRect::new(12, 250, 8, 9), DamageRect::new(14, 253, 6, 8)];
        render_world(&world, &mirror, &mut partial, 1024, 300, &clips);
        for y in 250..261 {
            // srgb(49/255 decoded * (1 - (254/255)^4)) = 1.578 bytes.
            assert_eq!(full[y * 1024 + 16], 0xff020202);
            assert_eq!(partial[y * 1024 + 16], full[y * 1024 + 16]);
        }
        let mut band = super::LinearBand::default();
        band.begin(1, 0, 1, true);
        let mut pixels = [0];
        for _ in 0..5 {
            band.over(0, &mut pixels[0], [1.; 3], 7. / 65025., 0);
        }
        band.finish(&mut pixels, 1);
        assert_eq!(pixels[0], 0x020202);
    }

    #[test]
    fn retained_ink_tracks_content_font_position_alignment_and_removal() {
        let mut world = RenderWorld::new();
        let id = world.create_node(spatial_record(0.0, 0.0, 4, 32));
        let run = world.create_text_run(Arc::from("HI"));
        let mut instance = nexa_render_core::TextInstance {
            run,
            style: TextStyle { font_size: 14.0, color: [255; 4], alignment: TextAlign::Left },
            paint_key: PaintKey { order: 0, layer: 0 },
        };
        world.set_text(id, instance.clone());
        world.sync_paint_index();
        let mut prepared = super::PreparedText::default();
        let mirror = TexturePixelMirror::new();
        let draw = |world: &RenderWorld, cache: &mut super::PreparedText| {
            let mut pixels = vec![0; 128 * 48];
            super::render_frame_cached(
                world, &mirror,
                &mut FrameTarget { buffer: &mut pixels, width: 128, height: 48 },
                &nexa_render_core::ViewData { origin: [0.0; 2], size: [128.0, 48.0] },
                &[], nexa_render_core::RenderOutputId::PRIMARY, cache,
            );
            pixels
        };
        let mut last = draw(&world, &mut prepared);
        assert!(last.iter().any(|&p| p != 0));
        for step in 0..6 {
            match step {
                0 => { world.set_text_run(run, Arc::from("Wide")); }
                1 => { world.update_node(id, spatial_record(4.0, 1.0, 110, 40)); }
                2 => instance.style.font_size = 18.0,
                3 => instance.style.alignment = TextAlign::Right,
                4 => instance.style.color = [255, 0, 0, 255],
                _ => { world.remove_text(id); }
            }
            if (2..=4).contains(&step) {
                world.set_text(id, instance.clone());
            }
            world.sync_paint_index();
            let next = draw(&world, &mut prepared);
            assert!(last != next, "unchanged at step {step}");
            assert!(next == draw(&world, &mut super::PreparedText::default()));
            last = next;
        }
        assert!(last.iter().all(|&p| p == 0));
    }

    #[test]
    fn text_slot_renders_through_run_table_and_skips_empty_or_transparent() {
        let mut world = RenderWorld::new();
        let mirror = TexturePixelMirror::new();
        let mut delta = RenderDelta::default();

        let entity = world.nodes.create(spatial_record(0.0, 20.0, 60, 20));
        delta
            .nodes_created
            .push((entity, *world.nodes.get(entity).unwrap()));
        let run = world.create_text_run(Arc::from("HI"));
        delta.text_runs.push(nexa_render_core::TextRunEvent::Set {
            run,
            content: Arc::from("HI"),
        });
        delta.texts_set.push((
            entity,
            nexa_render_core::TextInstance {
                run,
                style: TextStyle {
                    font_size: 14.0,
                    color: [255, 255, 255, 255],
                    alignment: TextAlign::Left,
                },
                paint_key: PaintKey {
                    order: entity.index as u64 * 4 + 2,
                    layer: 0,
                },
            },
        ));

        world.apply_delta(&delta);

        let mut drawn = vec![0xFF101010u32; 40 * 40];
        render_world(&world, &mirror, &mut drawn, 40, 40, &[]);
        assert_ne!(
            fnv1a(&drawn),
            fnv1a(&vec![0xFF101010u32; 40 * 40]),
            "text glyphs must reach the framebuffer"
        );

        let i = drawn.iter().position(|&pixel| pixel != 0xff101010).unwrap();
        let mut clipped = vec![0xff101010; 40 * 40];
        let clip = DamageRect::new((i % 40) as i32, (i / 40) as i32, 1, 1);
        render_world(&world, &mirror, &mut clipped, 40, 40, &[clip, clip]);
        assert_eq!(clipped[i], drawn[i]);
        assert_eq!(clipped.iter().filter(|&&p| p != 0xff101010).count(), 1);
        assert!(world.nodes.update(entity, spatial_record(0.0, 20.0, 4, 20)));
        assert!(i % 40 >= 4);
        let mut retained = drawn.clone();
        retained[i] = 0xff101010;
        render_world(&world, &mirror, &mut retained, 40, 40, &[clip]);
        assert_eq!(retained, drawn);

        // Zero-alpha style draws nothing (legacy skip rule).
        let mut world2 = world.clone();
        let mut transparent = world2
            .texts
            .iter()
            .next()
            .expect("text instance present")
            .1
            .clone();
        transparent.style.color = [255, 255, 255, 0];
        let id = world2.texts.iter().next().unwrap().0;
        assert!(world2.texts.set(id, transparent));
        let mut untouched = vec![0xFF101010u32; 40 * 40];
        render_world(&world2, &mirror, &mut untouched, 40, 40, &[]);
        assert_eq!(untouched, vec![0xFF101010u32; 40 * 40]);
    }

    /// Hidden nodes never enter the paint plan (visibility filter parity).
    #[test]
    fn invisible_node_is_skipped_by_the_paint_plan() {
        let mut world = RenderWorld::new();
        let mirror = TexturePixelMirror::new();
        let mut hidden = spatial_record(0.0, 0.0, 4, 4);
        hidden.visible = false;
        let _node = world.nodes.create(hidden);
        assert!(world.collect_paint_plan().is_empty());

        let mut buffer = vec![0u32; 16];
        render_world(&world, &mirror, &mut buffer, 4, 4, &[]);
        assert!(buffer.iter().all(|&p| p == 0));
    }

    /// Straight-alpha regression through the production image path: a fully
    /// transparent BGRA source (alpha 0, arbitrary hidden RGB) blended over an
    /// opaque destination must leave every destination word bit-exact.
    #[test]
    fn transparent_straight_alpha_image_leaves_opaque_destination_unchanged() {
        let mut world = RenderWorld::new();
        let mut mirror = TexturePixelMirror::new();
        let mut delta = RenderDelta::default();

        let node = world.nodes.create(spatial_record(0.0, 0.0, 4, 4));
        delta
            .nodes_created
            .push((node, *world.nodes.get(node).unwrap()));
        // Alpha 0 with deliberately varied hidden RGB.
        let hidden_rgb: [u32; 4] = [0x00FFFFFF, 0x00000000, 0x00FF00FF, 0x00123456];
        let words: Vec<u32> = (0..16).map(|i| hidden_rgb[i % hidden_rgb.len()]).collect();
        let handle = upload_image(&mut delta, &mut world, words, 4, 4, false);
        delta.images_set.push((
            node,
            ImageInstance {
                texture: handle,
                resampling: Default::default(),
                paint_key: PaintKey {
                    order: node.index as u64 * 4 + 1,
                    layer: 0,
                },
            },
        ));
        world.apply_delta(&delta);
        mirror.apply(&delta.textures);

        // Varied opaque destination so any channel touch is visible.
        let mut buffer: Vec<u32> = (0..16)
            .map(|i| 0xFF000000 | (i as u32 * 0x010101))
            .collect();
        let before = buffer.clone();
        render_world(&world, &mirror, &mut buffer, 4, 4, &[]);
        assert_eq!(buffer, before);
    }

    /// Partial-alpha regression through the production image path: source-over
    /// blends RGB with the legacy `(s*a + d*(255-a)) / 255` formula and forces
    /// the framebuffer word opaque.
    #[test]
    fn partial_alpha_image_blends_source_over_with_legacy_formula() {
        let mut world = RenderWorld::new();
        let mut mirror = TexturePixelMirror::new();
        let mut delta = RenderDelta::default();

        let node = world.nodes.create(spatial_record(0.0, 0.0, 4, 4));
        delta
            .nodes_created
            .push((node, *world.nodes.get(node).unwrap()));
        let handle = upload_image(&mut delta, &mut world, vec![0x80FFFFFF; 16], 4, 4, false);
        delta.images_set.push((
            node,
            ImageInstance {
                texture: handle,
                resampling: Default::default(),
                paint_key: PaintKey {
                    order: node.index as u64 * 4 + 1,
                    layer: 0,
                },
            },
        ));
        world.apply_delta(&delta);
        mirror.apply(&delta.textures);

        let mut buffer = vec![0xFF101010u32; 16];
        render_world(&world, &mirror, &mut buffer, 4, 4, &[]);
        // Inline legacy formula (not via `blend_bgra_word`) for 0x80 white
        // over 0x10 background: a=128, inv=127.
        let (sr, sg, sb) = (255u32, 255u32, 255u32);
        let (dr, dg, db) = (0x10u32, 0x10u32, 0x10u32);
        let (a, inv_a) = (0x80u32, 255 - 0x80u32);
        let expected = 0xFF000000
            | (((sr * a + dr * inv_a) / 255) << 16)
            | (((sg * a + dg * inv_a) / 255) << 8)
            | ((sb * a + db * inv_a) / 255);
        assert!(buffer.iter().all(|&p| p == expected));
    }

    /// Opaque-metadata regression through the production image path: the
    /// payload copies verbatim (alpha ignored), even when every source word
    /// is fully transparent straight-alpha.
    #[test]
    fn opaque_image_metadata_copies_payload_verbatim() {
        let mut world = RenderWorld::new();
        let mut mirror = TexturePixelMirror::new();
        let mut delta = RenderDelta::default();

        let node = world.nodes.create(spatial_record(0.0, 0.0, 4, 4));
        delta
            .nodes_created
            .push((node, *world.nodes.get(node).unwrap()));
        let words: Vec<u32> = (0..16).map(|i| i as u32 * 0x00010101).collect();
        let expected = words.clone();
        let handle = upload_image(&mut delta, &mut world, words, 4, 4, true);
        delta.images_set.push((
            node,
            ImageInstance {
                texture: handle,
                resampling: Default::default(),
                paint_key: PaintKey {
                    order: node.index as u64 * 4 + 1,
                    layer: 0,
                },
            },
        ));
        world.apply_delta(&delta);
        mirror.apply(&delta.textures);

        let mut buffer = vec![0xFF101010u32; 16];
        render_world(&world, &mirror, &mut buffer, 4, 4, &[]);
        assert_eq!(buffer, expected);
    }
}
