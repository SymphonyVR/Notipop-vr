//! // ponytail: provisional text raster, final home decided at R4
//!
//! Retained CPU text path. Shares glyph rasterization with the immediate
//! `src/engine/rendering/text_rect.rs` compatibility API: layout via
//! cosmic-text, glyph rasterization via swash, mask/color blending into a
//! softbuffer word buffer.
//!
//! The engine globals map onto shared equivalents:
//! - `get_global_font_system()` → the canonical `nexa_font` global (the R3
//!   copy used a crate-local bare `FontSystem::new()`; when the engine global
//!   gained the embedded Noto Sans JP face this fork silently fell back to a
//!   system font, so both were unified into `nexa-font`).
//! - thread-local `SWASH_CONTEXT` / `SWASH_CACHE` inside the draw call →
//!   identical thread-locals below.
//! - `SWASH_CACHE_ENTRIES` capacity atomic (default 4096) → identical static.
//!
//! The deprecated display-server-statics code path is NOT reproduced: the
//! kernels only ever called `draw_softbuffer_with_size_and_dirty_rects` with
//! explicit dimensions, so no `display_server` coupling crosses the firewall.

use cosmic_text::{CacheKey, CacheKeyFlags, PhysicalGlyph, SwashContent, SwashImage};
use nexa_font::write_global_font_system;
use nexa_render_core::{DamageRect, RenderNodeId, RenderWorld, TextAlign};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::{Angle, Format, Transform, Vector};
use swash::{Setting, Tag};

pub const DEFAULT_SWASH_CACHE_ENTRIES: usize = 4096;
static SWASH_CACHE_ENTRIES: AtomicUsize = AtomicUsize::new(DEFAULT_SWASH_CACHE_ENTRIES);

/// Cache-size tuning knob mirroring the engine's `text_rect` global; no
/// production caller yet (default-sized cache is the accepted operating point).
#[allow(dead_code)]
pub fn set_swash_cache_entries(entries: usize) {
    SWASH_CACHE_ENTRIES.store(entries.max(1), Ordering::Relaxed);
}

struct SwashCache {
    entries: HashMap<CacheKey, Option<Arc<SwashImage>>>,
    insertion_order: VecDeque<CacheKey>,
}

impl SwashCache {
    fn get_or_insert_with(
        &mut self,
        cache_key: CacheKey,
        limit: usize,
        render: impl FnOnce() -> Option<SwashImage>,
    ) -> &Option<Arc<SwashImage>> {
        if !self.entries.contains_key(&cache_key) {
            while self.entries.len() >= limit {
                let Some(oldest) = self.insertion_order.pop_front() else {
                    break;
                };
                self.entries.remove(&oldest);
            }
            self.entries.insert(cache_key, render().map(Arc::new));
            self.insertion_order.push_back(cache_key);
        }
        self.entries.get(&cache_key).unwrap()
    }
}

// Swash accumulates COLR layers onto transparent black in display space.
// Normalize those associated channels once, before caching. Bitmap PNGs
// already carry straight RGBA and must not be divided by coverage again.
fn normalize_color_outline(image: &mut SwashImage) {
    if !matches!(image.source, Source::ColorOutline(_)) { return; }
    for pixel in image.data.chunks_exact_mut(4) {
        let a = u16::from(pixel[3]);
        if a != 0 && a != 255 {
            for c in &mut pixel[..3] {
                *c = ((u16::from(*c) * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
}

/// Row-independent grayscale mask inputs. Keep coverage and opacity
/// separate until the blend; rounding their product to a byte loses ink.
struct MaskTint {
    rgb: [f32; 3],
    opacity_per_step: f32,
    opaque: u32,
}

impl MaskTint {
    fn new((r, g, b, a): (u8, u8, u8, u8)) -> Self {
        Self {
            rgb: [r, g, b].map(|c| nexa_render_core::SRGB_TO_LINEAR[c as usize]),
            opacity_per_step: f32::from(a) / (255. * 255.),
            opaque: u32::from_be_bytes([a, r, g, b]),
        }
    }

    #[inline]
    fn over(&self, band: &mut crate::paint::LinearBand, index: usize, dst: &mut u32, coverage: u8) {
        let alpha = if coverage == 255 && self.opaque >> 24 == 255 {
            1.
        } else {
            f32::from(coverage) * self.opacity_per_step
        };
        band.over(index, dst, self.rgb, alpha, 0xff000000);
    }
}

/// Window-local CPU raster derivatives, never scene or texture authority.
/// The font face, weight and shaping mode are fixed by `update_layout`.
#[derive(Default)]
pub struct PreparedText {
    pub(crate) band: crate::paint::LinearBand,
    pub(crate) band_masks: Vec<u64>,
    runs: HashMap<RenderNodeId, ProvisionalTextRect>,
    /// Single scratch shaping buffer reused across text changes so updating a
    /// run never reallocates a `cosmic_text::Buffer` or retains one per node.
    scratch_buffer: Option<cosmic_text::Buffer>,
}

impl PreparedText {
    /// Prepare changed runs before painting. Moving or recoloring a label
    /// only updates its integer origin or tint, not its shaped glyphs.
    pub(crate) fn prepare(&mut self, world: &RenderWorld, output: nexa_render_core::RenderOutputId) {
        if world.texts.is_empty() {
            self.runs.clear();
            self.scratch_buffer = None;
            return;
        }
        self.runs
            .retain(|id, _| world.texts.get(*id).is_some() && world.nodes.get(*id).is_some());
        for (id, instance) in world.texts.iter() {
            let Some(node) = world.nodes.get(id) else {
                continue;
            };
            if !node.visible || !node.output.targets(output) {
                continue;
            }
            if instance.style.color[3] == 0 {
                if let Some(rect) = self.runs.get_mut(&id) {
                    rect.color.3 = 0;
                }
                continue;
            }
            let Some(content) = world.text_run_content_ref(instance.run) else {
                self.runs.remove(&id);
                continue;
            };
            if content.is_empty() {
                self.runs.remove(&id);
                continue;
            }
            let style = &instance.style;
            let [r, g, b, a] = style.color;
            let color = (r, g, b, a);
            let rect = match self.runs.entry(id) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    let mut rect = ProvisionalTextRect::empty(Arc::clone(content), node.w, node.h);
                    rect.reprepare_current(
                        &mut self.scratch_buffer,
                        node.w,
                        node.h,
                        style.font_size,
                        color,
                    );
                    slot.insert(rect)
                }
                std::collections::hash_map::Entry::Occupied(slot) => {
                    let rect = slot.into_mut();
                    if rect.font_size.to_bits() != style.font_size.to_bits()
                        || (!Arc::ptr_eq(&rect.text, content) && &rect.text != content)
                    {
                        rect.text = Arc::clone(content);
                        rect.reprepare_current(
                            &mut self.scratch_buffer,
                            node.w,
                            node.h,
                            style.font_size,
                            color,
                        );
                    }
                    rect
                }
            };
            if rect.height != node.h {
                rect.select_height(node.h);
            }
            rect.color = color;
            let x = match style.alignment {
                TextAlign::Left => node.x + 8.0,
                TextAlign::Center => node.x + (node.w as f32 - rect.advance) / 2.0,
                TextAlign::Right => node.x + node.w as f32 - rect.advance - 16.0,
            };
            rect.set_position(
                x.round() as i32,
                (node.y + node.h as f32 * 0.5 + rect.baseline).round() as i32,
            );
        }
    }

    pub(crate) fn ink_bounds(&self, id: RenderNodeId) -> Option<DamageRect> {
        let rect = self.runs.get(&id)?;
        let mut bounds = rect.ink?;
        bounds.x = bounds.x.saturating_add(rect.x);
        bounds.y = bounds.y.saturating_add(rect.y);
        (rect.color.3 != 0).then_some(bounds)
    }

    pub(crate) fn visible(
        &self,
        id: RenderNodeId,
        damage: &[DamageRect],
    ) -> Option<&ProvisionalTextRect> {
        let bounds = self.ink_bounds(id)?;
        if !damage.is_empty() && !damage.iter().any(|d| d.intersects(&bounds)) {
            return None;
        }
        self.runs.get(&id)
    }
}

struct PreparedGlyph {
    x: i32,
    y: i32,
    image: Arc<SwashImage>,
}

struct LinePrefix {
    top: f32,
    advance: f32,
    ink: Option<DamageRect>,
    glyph_count: usize,
}

/// Raster-only subset of the legacy `TextRect`: exactly the state the layout +
/// blit path reads. Cursor/newline/editable state belongs to the engine-side
/// widget and never crossed into pixel output.
pub(crate) struct ProvisionalTextRect {
    text: Arc<str>,
    x: i32,
    y: i32,
    advance: f32,
    baseline: f32,
    ink: Option<DamageRect>,
    glyphs: Vec<PreparedGlyph>,
    lines: Vec<LinePrefix>,
    visible_glyphs: usize,
    /// Layout box mirror; the raster reads the slug metrics, not this field.
    #[allow(dead_code)]
    width: u32,
    height: u32,
    font_size: f32,
    color: (u8, u8, u8, u8),
    #[cfg(test)]
    slug_buffer: Option<cosmic_text::Buffer>,
}

impl ProvisionalTextRect {
    fn empty(text: Arc<str>, width: u32, height: u32) -> Self {
        Self {
            text,
            x: 0,
            y: 0,
            advance: 0.0,
            baseline: 0.0,
            ink: None,
            glyphs: Vec::new(),
            lines: Vec::new(),
            visible_glyphs: 0,
            width,
            height,
            font_size: 0.0,
            color: (0, 0, 0, 0),
            #[cfg(test)]
            slug_buffer: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn new(
        text: impl Into<Arc<str>>,
        x: f32,
        y: f32,
        width: u32,
        height: u32,
        font_size: f32,
        color: (u8, u8, u8, u8),
    ) -> Self {
        let mut rect = Self {
            text: text.into(),
            x: x.round() as i32,
            y: y.round() as i32,
            advance: 0.0,
            baseline: 0.0,
            ink: None,
            glyphs: Vec::new(),
            lines: Vec::new(),
            visible_glyphs: 0,
            width,
            height,
            font_size,
            color,
            slug_buffer: None,
        };
        rect.update_layout();
        rect
    }

    /// Reshape and raster-prepare `self.text` in place using a shared scratch
    /// `cosmic_text::Buffer`, retaining `glyphs`/`lines` capacities and
    /// acquiring the global font-system lock only once.
    fn reprepare_current(
        &mut self,
        scratch: &mut Option<cosmic_text::Buffer>,
        width: u32,
        height: u32,
        font_size: f32,
        color: (u8, u8, u8, u8),
    ) {
        self.width = width;
        self.height = height;
        self.font_size = font_size;
        self.color = color;
        self.advance = 0.0;
        self.baseline = font_size * 0.30;
        self.ink = None;
        self.glyphs.clear();
        self.lines.clear();
        self.visible_glyphs = 0;

        if self.text.is_empty() {
            return;
        }

        let metrics = cosmic_text::Metrics::new(self.font_size, self.font_size * 1.2);
        let cosmic_color =
            cosmic_text::Color::rgba(self.color.0, self.color.1, self.color.2, self.color.3);
        let attrs = cosmic_text::Attrs::new()
            .family(cosmic_text::Family::Name("Noto Sans JP"))
            .weight(cosmic_text::Weight::MEDIUM)
            .color(cosmic_color);

        {
            let mut font_system = write_global_font_system();
            let mut buf = match scratch.take() {
                Some(mut existing) => {
                    let prev = existing.metrics();
                    if prev.font_size.to_bits() != metrics.font_size.to_bits()
                        || prev.line_height.to_bits() != metrics.line_height.to_bits()
                    {
                        // Clear stale lines first so cosmic-text's set_metrics_and_size
                        // does not relayout/reshape the previous run before set_text replaces it.
                        existing.lines.clear();
                        existing.set_metrics_and_size(&mut font_system, metrics, None, None);
                    }
                    existing
                }
                None => {
                    let mut created = cosmic_text::Buffer::new(&mut font_system, metrics);
                    created.set_size(&mut font_system, None, None);
                    created
                }
            };

            // cosmic-text 0.18 `Buffer::set_text` already calls `shape_until_scroll`.
            buf.set_text(
                &mut font_system,
                &self.text,
                &attrs,
                cosmic_text::Shaping::Advanced,
                None,
            );

            self.prepare_ink_from_buffer(&mut font_system, &buf);
            // Bound peak scratch retention after transient giant multiline strings.
            if buf.lines.capacity() <= 64 {
                *scratch = Some(buf);
            }
        }
        self.select_height(self.height);
    }

    /// Position-only update reuses the existing glyph layout (both render
    /// paths apply x/y at draw time). The legacy dirty-queue push is an
    /// engine-global scene policy and intentionally stays behind.
    pub(crate) const fn set_position(&mut self, x: i32, y: i32) {
        self.x = x;
        self.y = y;
    }

    #[cfg(test)]
    fn update_layout(&mut self) {
        if self.text.is_empty() {
            self.slug_buffer = None;
            return;
        }

        let mut font_system = write_global_font_system();
        let mut buffer = cosmic_text::Buffer::new(
            &mut font_system,
            cosmic_text::Metrics::new(self.font_size, self.font_size * 1.2),
        );

        let cosmic_color =
            cosmic_text::Color::rgba(self.color.0, self.color.1, self.color.2, self.color.3);

        buffer.set_text(
            &mut font_system,
            &self.text,
            &cosmic_text::Attrs::new()
                .family(cosmic_text::Family::Name("Noto Sans JP"))
                .weight(cosmic_text::Weight::MEDIUM)
                .color(cosmic_color),
            cosmic_text::Shaping::Advanced,
            None,
        );

        // No wrapping. Retain line prefixes so resizing never reshapes.
        buffer.set_size(&mut font_system, None, None);

        self.slug_buffer = Some(buffer);
    }

    #[cfg(test)]
    fn prepare_ink(&mut self) {
        {
            let mut font_system = write_global_font_system();
            if let Some(buf) = self.slug_buffer.take() {
                self.prepare_ink_from_buffer(&mut font_system, &buf);
            } else {
                self.baseline = self.font_size * 0.30;
            }
        }
        self.select_height(self.height);
    }

    fn prepare_ink_from_buffer(
        &mut self,
        font_system: &mut cosmic_text::FontSystem,
        buf: &cosmic_text::Buffer,
    ) {
        self.baseline = self.font_size * 0.30;

        thread_local! {
            static SWASH_CONTEXT: std::cell::RefCell<ScaleContext> =
                std::cell::RefCell::new(ScaleContext::new());
            static SWASH_CACHE: std::cell::RefCell<SwashCache> = std::cell::RefCell::new(SwashCache {
                entries: HashMap::new(),
                insertion_order: VecDeque::new(),
            });
        }

        SWASH_CONTEXT.with(|ctx_cell| {
            SWASH_CACHE.with(|cache_cell| {
                let mut context = ctx_cell.borrow_mut();
                let mut cache = cache_cell.borrow_mut();
                let cache_limit = SWASH_CACHE_ENTRIES.load(Ordering::Relaxed).max(1);
                let mut first_line_y = None;
                for run in buf.layout_runs() {
                    let line_y = *first_line_y.get_or_insert_with(|| {
                        self.baseline = run.line_y - (run.line_top + run.line_height * 0.5);
                        run.line_y
                    });
                    self.advance = self.advance.max(run.line_w);
                    for glyph in run.glyphs {
                        let PhysicalGlyph { cache_key, x, y } =
                            glyph.physical((0.0, run.line_y - line_y), 1.0);

                        let image = cache.get_or_insert_with(cache_key, cache_limit, || {
                            render_glyph(&mut context, font_system, cache_key)
                        });

                        if let Some(image) = image {
                            let x = x.saturating_add(image.placement.left);
                            let y = y.saturating_sub(image.placement.top);
                            let bounds = DamageRect::new(
                                x,
                                y,
                                image.placement.width,
                                image.placement.height,
                            );
                            if bounds.w != 0 && bounds.h != 0 {
                                self.ink =
                                    Some(self.ink.map_or(bounds, |ink| ink.merge(&bounds)));
                                self.glyphs.push(PreparedGlyph {
                                    x,
                                    y,
                                    image: Arc::clone(image),
                                });
                            }
                        }
                    }
                    // With no wrapping each logical line has one layout
                    // line. Match cosmic-text's LayoutRunIter height test.
                    let ascent = buf.lines[run.line_i].layout_opt().unwrap()[0].max_ascent;
                    self.lines.push(LinePrefix {
                        top: run.line_y - ascent,
                        advance: self.advance,
                        ink: self.ink,
                        glyph_count: self.glyphs.len(),
                    });
                }
            });
        });
    }

    fn select_height(&mut self, height: u32) {
        self.height = height;
        let last = self.lines.iter().take_while(|line| line.top <= height as f32).last();
        self.visible_glyphs = last.map_or(0, |line| line.glyph_count);
        self.ink = last.and_then(|line| line.ink);
        self.advance = last.map_or(0.0, |line| line.advance);
    }

    pub(crate) fn draw_softbuffer_with_size_and_dirty_rects(
        &self,
        buffer: &mut [u32],
        window_width: u32,
        window_height: u32,
        dirty_rects: &[DamageRect],
        partitioned: bool,
        band: &mut crate::paint::LinearBand,
    ) {
        if self.color.3 == 0 { return; }
        let tint = MaskTint::new(self.color);
        for glyph in &self.glyphs[..self.visible_glyphs] {
            let image = &glyph.image;
            let base_x = self.x.saturating_add(glyph.x);
            let base_y = self.y.saturating_add(glyph.y);
            let w = image.placement.width as i32;
            let h = image.placement.height as i32;
            let left = base_x.max(0);
            let top = base_y.max(band.top as i32);
            let right = base_x.saturating_add(w).min(window_width as i32);
            let bottom = base_y.saturating_add(h).min(window_height.min(band.bottom) as i32);
            if left >= right || top >= bottom {
                continue;
            }
            let bounds = DamageRect::new(left, top, (right - left) as u32, (bottom - top) as u32);
            let mut draw = |clip: DamageRect| {
                if !bounds.intersects(&clip) {
                    return;
                }
                let rows = top.max(clip.y) - base_y
                    ..bottom.min(clip.y.saturating_add_unsigned(clip.h)) - base_y;
                let cols = left.max(clip.x) - base_x
                    ..right.min(clip.x.saturating_add_unsigned(clip.w)) - base_x;
                match image.content {
                    SwashContent::Mask => {
                        for row in rows {
                            let src_row = (row * w) as usize;
                            let screen_y = base_y + row;
                            if screen_y < 0 || screen_y >= window_height as i32 {
                                continue;
                            }
                            for col in cols.clone() {
                                let coverage = image.data[src_row + col as usize];
                                if coverage == 0 {
                                    continue;
                                }
                                let screen_x = base_x + col;
                                if screen_x < 0 || screen_x >= window_width as i32 {
                                    continue;
                                }
                                let idx = (screen_y * window_width as i32 + screen_x) as usize;
                                if let Some(pixel) = buffer.get_mut(idx) {
                                    tint.over(band, idx, pixel, coverage);
                                }
                            }
                        }
                    }
                    SwashContent::Color => {
                        for row in rows {
                            let src_row = (row * w * 4) as usize;
                            let screen_y = base_y + row;
                            if screen_y < 0 || screen_y >= window_height as i32 {
                                continue;
                            }
                            for col in cols.clone() {
                                let i = src_row + col as usize * 4;
                                let coverage = image.data[i + 3];
                                if coverage == 0 {
                                    continue;
                                }
                                let screen_x = base_x + col;
                                if screen_x < 0 || screen_x >= window_width as i32 {
                                    continue;
                                }
                                let idx = (screen_y * window_width as i32 + screen_x) as usize;
                                let Some(pixel) = buffer.get_mut(idx) else {
                                    continue;
                                };
                                // Only text opacity modulates intrinsic glyph ink.
                                let rgb = [image.data[i], image.data[i + 1], image.data[i + 2]]
                                    .map(|c| nexa_render_core::SRGB_TO_LINEAR[c as usize]);
                                let alpha = f32::from(coverage) * tint.opacity_per_step;
                                band.over(idx, pixel, rgb, alpha, 0xff000000);
                            }
                        }
                    }
                    SwashContent::SubpixelMask => {
                        println!(
                            "[WARN] SubpixelMask glyph content not supported on CPU renderer; skipping"
                        );
                    }
                }
            };
            if dirty_rects.is_empty() {
                draw(bounds);
            } else if partitioned {
                for &clip in dirty_rects {
                    draw(clip);
                }
            } else {
                DamageRect::stream_union(dirty_rects, bounds, draw);
            }
        }
    }
}

/// Rasterize a single glyph via swash with NO hinting, matching the GPU
/// (ttf-parser outline) path. Color glyphs (COLR/CBDT) are returned as
/// `Content::Color` (4 bytes/pixel straight RGBA).
pub fn render_glyph(
    context: &mut ScaleContext,
    font_system: &mut cosmic_text::FontSystem,
    cache_key: CacheKey,
) -> Option<SwashImage> {
    let font = match font_system.get_font(cache_key.font_id, cache_key.font_weight) {
        Some(some) => some,
        None => {
            println!("did not find font {:?}", cache_key.font_id);
            return None;
        }
    };

    let variable_weight = font
        .as_swash()
        .variations()
        .find_by_tag(Tag::from_be_bytes(*b"wght"));
    let mut scaler = context
        .builder(font.as_swash())
        .size(f32::from_bits(cache_key.font_size_bits))
        .hint(false);
    if let Some(variation) = variable_weight {
        scaler = scaler.variations(std::iter::once(Setting {
            tag: Tag::from_be_bytes(*b"wght"),
            value: f32::from(cache_key.font_weight.0)
                .clamp(variation.min_value(), variation.max_value()),
        }));
    }
    let mut scaler = scaler.build();

    let offset = Vector::new(cache_key.x_bin.as_float(), cache_key.y_bin.as_float());

    let mut image = Render::new(&[
        Source::ColorOutline(0),
        Source::ColorBitmap(StrikeWith::BestFit),
        Source::Outline,
    ])
    .format(Format::Alpha)
    .offset(offset)
    .transform(if cache_key.flags.contains(CacheKeyFlags::FAKE_ITALIC) {
        Some(Transform::skew(
            Angle::from_degrees(14.0),
            Angle::from_degrees(0.0),
        ))
    } else {
        None
    })
    .render(&mut scaler, cache_key.glyph_id)?;
    normalize_color_outline(&mut image);
    Some(image)
}

#[cfg(test)]
mod tests {
    use super::{ProvisionalTextRect, render_glyph};
    use cosmic_text::{Family, Weight};
    use swash::scale::ScaleContext;

    #[test]
    fn color_bitmap_preserves_ink_and_applies_style_opacity_once() {
        use super::{DamageRect, PreparedGlyph, Source, StrikeWith, SwashContent, SwashImage};
        let mut image = SwashImage::new();
        image.source = Source::ColorBitmap(StrikeWith::BestFit);
        image.content = SwashContent::Color;
        image.placement.width = 4;
        image.placement.height = 1;
        image.data = vec![255,0,0,128, 128,65,12,255, 255,255,255,0, 255,255,255,255];
        super::normalize_color_outline(&mut image);
        let mut rect = ProvisionalTextRect::new("X", 0., 0., 4, 1, 16., (0,255,0,128));
        rect.glyphs.push(PreparedGlyph { x: 0, y: 0, image: std::sync::Arc::new(image) });
        rect.visible_glyphs = 1;
        let mut band = crate::paint::LinearBand::default();
        let mut pixels = [0xff000000; 4];
        rect.draw_softbuffer_with_size_and_dirty_rects(&mut pixels,4,1,&[],true,&mut band);
        assert_eq!(pixels[0], 0xff890000);
        assert_eq!(pixels[1], 0xff5d2d06);
        assert_eq!(pixels[3], 0xffbcbcbc);
        assert_eq!(pixels[2], 0xff000000);
        let full = pixels;
        pixels.fill(0xff000000);
        let clips = [DamageRect::new(0,0,2,1),DamageRect::new(1,0,3,1)];
        rect.draw_softbuffer_with_size_and_dirty_rects(&mut pixels,4,1,&clips,false,&mut band);
        assert_eq!(pixels, full);
        rect.color.3 = 255;
        rect.draw_softbuffer_with_size_and_dirty_rects(&mut pixels,4,1,&[],true,&mut band);
        assert_eq!(pixels[1], 0xff80410c);
        rect.color.3 = 0;
        pixels.fill(0xff103060);
        rect.draw_softbuffer_with_size_and_dirty_rects(&mut pixels,4,1,&[],true,&mut band);
        assert_eq!(pixels, [0xff103060;4]);

        // Exercise the production retained painter, including its linear
        // band, overlapping ink and a style-only change to this cached run.
        use nexa_render_core::{Bounds, OutputSelector, PaintKey, RenderOutputId, RenderWorld,
                               SpatialRecord, TextAlign, TextInstance, TextStyle, ViewData};
        let mut world = RenderWorld::new();
        let id = world.create_node(SpatialRecord {
            x: -8., y: -0.5, w: 4, h: 1, visible: true, spawn_order: 0, output: OutputSelector::All,
            bounds: Bounds { min_x: -8., min_y: -0.5, max_x: -4., max_y: 0.5 },
        });
        let run = world.create_text_run(std::sync::Arc::clone(&rect.text));
        world.set_text(id, TextInstance {
            run, paint_key: PaintKey { layer: 0, order: 0 },
            style: TextStyle { font_size: 16., alignment: TextAlign::Left, color: [0,255,0,128] },
        });
        world.sync_paint_index();
        rect.ink = Some(DamageRect::new(0,0,4,1));
        rect.glyphs.push(PreparedGlyph {
            x: 0, y: 0, image: std::sync::Arc::clone(&rect.glyphs[0].image),
        });
        rect.visible_glyphs = 2;
        let mut cache = super::PreparedText::default();
        cache.runs.insert(id, rect);
        pixels.fill(0xff000000);
        crate::render_frame_cached(
            &world, &crate::TexturePixelMirror::new(),
            &mut crate::FrameTarget { buffer: &mut pixels, width: 4, height: 1 },
            &ViewData { origin: [0.;2], size: [4.,1.] }, &clips, RenderOutputId::PRIMARY, &mut cache,
        );
        assert_eq!(pixels, [0xffb10000, 0xff703809, 0xff000000, 0xffe1e1e1]);

        let mut outline = SwashImage::new();
        outline.source = Source::ColorOutline(0);
        outline.content = SwashContent::Color;
        outline.data = vec![128,64,0,128, 0,0,0,0];
        super::normalize_color_outline(&mut outline);
        assert_eq!(outline.data, [255,128,0,128, 0,0,0,0]);
    }

    #[test]
    fn mask_tint_resolves_coverage_and_opacity_once() {
        for rgba in [(255, 255, 255, 255), (128, 65, 12, 128), (255, 0, 0, 1)] {
            let tint = super::MaskTint::new(rgba);
            for coverage in 0..=255 {
                let mut pixel = 0xff103060;
                tint.over(&mut crate::paint::LinearBand::default(), 0, &mut pixel, coverage);
                let rgb = pixel.to_be_bytes();
                let decode = |v: u8| {
                    let c = f64::from(v) / 255.;
                    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
                };
                let alpha = f64::from(coverage) * f64::from(rgba.3) / 65025.;
                for ((src, dst), &actual) in [rgba.0, rgba.1, rgba.2].into_iter()
                    .zip([16, 48, 96]).zip(&rgb[1..]) {
                    let v = decode(src) * alpha + decode(dst) * (1. - alpha);
                    let out = if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.powf(1. / 2.4) - 0.055 };
                    assert!(actual.abs_diff((out * 255.).round() as u8) <= 1);
                }
            }
        }
    }

    #[test]
    fn retained_height_matches_constrained_multiline_layout() {
        let mut rect = ProvisionalTextRect::new(
            "I\nWWWW\nIII", 0., 0., 160, 12, 16., (255, 255, 255, 255),
        );
        let mut oracle = rect.slug_buffer.as_ref().unwrap().clone();
        rect.prepare_ink();
        let mut fonts = super::write_global_font_system();
        for height in (0..64).chain((0..64).rev()) {
            oracle.set_size(&mut fonts, None, Some(height as f32));
            rect.select_height(height);
            let width = oracle.layout_runs().map(|r| r.line_w).fold(0f32, f32::max);
            let count: usize = oracle.layout_runs().map(|r| r.glyphs.len()).sum();
            assert_eq!(rect.advance, width, "alignment width at {height}");
            assert_eq!(rect.visible_glyphs, count, "ink prefix at {height}");
        }
    }

    /// Regression guard for the R3 fork drift: the neutral CPU raster must lay
    /// out with exactly the engine legacy / GPU-arm typography semantics —
    /// family "Noto Sans JP" (resolved against the canonical embedded face in
    /// `nexa-font`, never a silent system fallback) at `Weight::MEDIUM`.
    #[test]
    fn layout_requests_noto_sans_jp_medium_from_the_canonical_font_system() {
        let rect = ProvisionalTextRect::new(
            "Noto".to_string(),
            0.0,
            0.0,
            64,
            32,
            16.0,
            (255, 255, 255, 255),
        );
        let buffer = rect
            .slug_buffer
            .expect("non-empty text must produce a layout buffer");
        let attrs = buffer.lines[0].attrs_list().defaults();
        assert!(
            matches!(&attrs.family, Family::Name(name) if *name == "Noto Sans JP"),
            "layout family drifted from the canonical \"Noto Sans JP\" request: {:?}",
            attrs.family
        );
        assert_eq!(
            attrs.weight,
            Weight::MEDIUM,
            "layout weight drifted from the canonical Weight::MEDIUM request"
        );
    }

    #[test]
    fn rasterizer_applies_the_medium_variable_axis() {
        let rect = ProvisionalTextRect::new(
            "A".to_string(),
            0.0,
            0.0,
            64,
            64,
            32.0,
            (255, 255, 255, 255),
        );
        let mut medium_key = rect
            .slug_buffer
            .as_ref()
            .and_then(|buffer| buffer.layout_runs().next())
            .and_then(|run| run.glyphs.first())
            .expect("Noto Sans JP must shape A")
            .physical((0.0, 0.0), 1.0)
            .cache_key;
        assert_eq!(medium_key.font_weight, Weight::MEDIUM);

        let mut font_system = nexa_font::write_global_font_system();
        let mut context = ScaleContext::new();
        let medium = render_glyph(&mut context, &mut font_system, medium_key)
            .expect("Medium Noto Sans JP glyph must rasterize");
        medium_key.font_weight = Weight::THIN;
        let thin = render_glyph(&mut context, &mut font_system, medium_key)
            .expect("Thin Noto Sans JP glyph must rasterize");

        assert_ne!(
            medium.data, thin.data,
            "Medium and Thin raster output must not collapse to the same variable-font instance"
        );
    }

    #[test]
    fn prepared_text_reuses_scratch_buffer_and_matches_fresh_render() {
        use nexa_render_core::{
            Bounds, OutputSelector, PaintKey, RenderOutputId, RenderWorld, SpatialRecord,
            TextAlign, TextInstance, TextStyle, ViewData,
        };
        use std::sync::Arc;

        let mut world = RenderWorld::new();
        let w = 256u32;
        let h = 64u32;
        let make_node = |world: &mut RenderWorld, y: f32, nh: u32| {
            world.create_node(SpatialRecord {
                x: 0.0,
                y,
                w,
                h: nh,
                visible: true,
                spawn_order: 0,
                output: OutputSelector::All,
                bounds: Bounds { min_x: 0.0, min_y: y, max_x: w as f32, max_y: y + nh as f32 },
            })
        };
        let id = make_node(&mut world, 0.0, h);
        let run = world.create_text_run(Arc::from("1.15 m"));
        world.set_text(
            id,
            TextInstance {
                run,
                paint_key: PaintKey { layer: 0, order: 0 },
                style: TextStyle {
                    font_size: 22.0,
                    alignment: TextAlign::Right,
                    color: [240, 245, 255, 255],
                },
            },
        );
        world.sync_paint_index();

        let mut reused = super::PreparedText::default();
        let view = ViewData { origin: [0.0; 2], size: [w as f32, h as f32] };
        let mirror = crate::TexturePixelMirror::new();
        let mut reused_px = vec![0xff000000u32; (w * h) as usize];
        let mut fresh_px = vec![0xff000000u32; (w * h) as usize];

        let mut check_step = |reused_px: &mut [u32], text: &str, font_size: f32, color: [u8; 4], nh: u32| -> (*const super::PreparedGlyph, usize) {
            world.update_node(
                id,
                SpatialRecord {
                    x: 0.0,
                    y: 0.0,
                    w,
                    h: nh,
                    visible: true,
                    spawn_order: 0,
                    output: OutputSelector::All,
                    bounds: Bounds { min_x: 0.0, min_y: 0.0, max_x: w as f32, max_y: nh as f32 },
                },
            );
            world.set_text_run(run, Arc::from(text));
            world.set_text(
                id,
                TextInstance {
                    run,
                    paint_key: PaintKey { layer: 0, order: 0 },
                    style: TextStyle {
                        font_size,
                        alignment: TextAlign::Right,
                        color,
                    },
                },
            );
            reused_px.fill(0xff000000);
            crate::render_frame_cached(
                &world,
                &mirror,
                &mut crate::FrameTarget { buffer: reused_px, width: w, height: h },
                &view,
                &[],
                RenderOutputId::PRIMARY,
                &mut reused,
            );
            let mut fresh = super::PreparedText::default();
            fresh_px.fill(0xff000000);
            crate::render_frame_cached(
                &world,
                &mirror,
                &mut crate::FrameTarget { buffer: &mut fresh_px, width: w, height: h },
                &view,
                &[],
                RenderOutputId::PRIMARY,
                &mut fresh,
            );
            assert_eq!(reused_px, fresh_px.as_slice(), "mismatch for {text:?} @ {font_size}");
            assert!(reused_px.iter().any(|&p| p != 0xff000000), "expected visible ink for {text:?}");
            assert!(reused.scratch_buffer.is_some());
            assert!(reused.runs[&id].slug_buffer.is_none());
            (reused.runs[&id].glyphs.as_ptr(), reused.runs[&id].glyphs.capacity())
        };

        // Independent legacy oracle check on the initial run.
        let (ptr1, cap1) = check_step(&mut reused_px, "1.15 m", 22.0, [240, 245, 255, 255], h);
        let mut legacy_rect = ProvisionalTextRect::new(
            "1.15 m",
            0.0,
            0.0,
            w,
            h,
            22.0,
            (240, 245, 255, 255),
        );
        legacy_rect.prepare_ink();
        let lx = (w as f32 - legacy_rect.advance - 16.0).round() as i32;
        let ly = (h as f32 * 0.5 + legacy_rect.baseline).round() as i32;
        legacy_rect.set_position(lx, ly);
        let mut legacy_px = vec![0xff000000u32; (w * h) as usize];
        legacy_rect.draw_softbuffer_with_size_and_dirty_rects(
            &mut legacy_px,
            w,
            h,
            &[],
            true,
            &mut crate::paint::LinearBand::default(),
        );
        assert_eq!(reused_px, legacy_px, "reprepare diverged from legacy ProvisionalTextRect::new");

        // Same-length update retains exact Vec backing buffer (no realloc).
        let (ptr2, cap2) = check_step(&mut reused_px, "2.85 m", 22.0, [240, 245, 255, 255], h);
        assert_eq!(cap2, cap1);
        assert_eq!(ptr2, ptr1, "glyphs Vec unexpectedly reallocated on equal-length update");

        // Color-only update keeps the same glyphs Vec pointer.
        let (ptr3, _) = check_step(&mut reused_px, "2.85 m", 22.0, [120, 220, 140, 255], h);
        assert_eq!(ptr3, ptr1);

        // Multi-line + font-size change + height-clip resize + shorter-after-longer.
        let _ = check_step(&mut reused_px, "1234.56 ms\nline2", 18.0, [240, 245, 255, 255], h);
        let _ = check_step(&mut reused_px, "1234.56 ms\nline2", 18.0, [240, 245, 255, 255], 16);
        let (ptr_short, cap_long) = check_step(&mut reused_px, "0.5", 22.0, [240, 245, 255, 255], h);
        assert!(cap_long >= cap1 && !ptr_short.is_null());

        // Sibling alternating font sizes + empty-string removal while sibling stays live.
        let id2 = make_node(&mut world, 32.0, 32);
        let run2 = world.create_text_run(Arc::from("HDR"));
        world.set_text(
            id2,
            TextInstance {
                run: run2,
                paint_key: PaintKey { layer: 0, order: 1 },
                style: TextStyle {
                    font_size: 16.0,
                    alignment: TextAlign::Left,
                    color: [200, 210, 225, 255],
                },
            },
        );
        world.sync_paint_index();
        reused.prepare(&world, RenderOutputId::PRIMARY);
        assert_eq!(reused.runs.len(), 2);
        world.set_text_run(run, Arc::from(""));
        reused.prepare(&world, RenderOutputId::PRIMARY);
        assert_eq!(reused.runs.len(), 1);
        assert!(reused.scratch_buffer.is_some());

        // Removing all text releases both run entries and the shared scratch buffer.
        world.texts.remove(id);
        world.texts.remove(id2);
        reused.prepare(&world, RenderOutputId::PRIMARY);
        assert!(reused.runs.is_empty());
        assert!(reused.scratch_buffer.is_none());
    }
}
