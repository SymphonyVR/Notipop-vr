pub mod filter;
pub mod queue;

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

pub use filter::{DropReason, FilterDecision, NotificationFilter, PermissionState};
pub use queue::{ActiveNotification, EnqueueOutcome, NotificationQueue, QueueEvent, QueueStats};

/// Maximum memory budget (bytes) allowed inside `image` decoding (32 MiB hard cap).
pub const MAX_ICON_DECODE_ALLOC_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum source image edge accepted before downscaling (prevents decompression bombs).
pub const MAX_ICON_SOURCE_EDGE: u32 = 2048;

/// Maximum total queued image payload bytes across the reactive event channel (32 MiB hard cap).
pub const MAX_INFLIGHT_IMAGE_BYTES: usize = 32 * 1024 * 1024;
/// Platform-unique identifier for an OS notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NotificationId(pub u64);

/// Platform-independent notification payload stored inside the bounded queue.
///
/// Icons are deliberately NOT stored inside each `Notification`; they live in
/// [`IconCache`] keyed either by `icon_key` (per-notification custom image such as a Discord PFP)
/// or by `app_id` (reusable application logo) so repeated notifications share one buffer.
///
/// Privacy invariant: [`fmt::Debug`] redacts `title` and `body` to byte counts
/// so diagnostic logs never inadvertently leak message contents.
#[derive(Clone, PartialEq, Eq)]
pub struct Notification {
    pub id: NotificationId,
    pub app_id: String,
    pub app_name: String,
    pub title: String,
    pub body: String,
    pub created_at: SystemTime,
    /// Optional content-addressed key inside [`IconCache`] for a per-notification custom image
    /// (e.g. `"img:<hash>"`). When `None`, the renderer looks up the app's logo under `app_id`.
    pub icon_key: Option<String>,
}

impl fmt::Debug for Notification {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Notification")
            .field("id", &self.id)
            .field("app_id", &self.app_id)
            .field("app_name", &self.app_name)
            .field("title_bytes", &self.title.len())
            .field("body_bytes", &self.body.len())
            .field("created_at", &self.created_at)
            .field("has_custom_icon", &self.icon_key.is_some())
            .finish()
    }
}

/// Decoded application icon ready for zero-copy upload into NexaEngine's
/// `TexturePixelMirror` (tightly packed BGRA8 bytes matching `Bgra8Unorm`).
#[derive(Clone, PartialEq, Eq)]
pub struct AppIcon {
    pub width: u32,
    pub height: u32,
    pub bgra: Arc<Vec<u8>>,
    pub revision: u64,
}

impl fmt::Debug for AppIcon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppIcon")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bytes", &self.bgra.len())
            .field("revision", &self.revision)
            .finish()
    }
}

impl AppIcon {
    /// Build an `AppIcon` from tightly packed straight RGBA8 bytes, converting once into BGRA8
    /// and applying the concentric rounded-rect corner mask so full-bleed square icons fit
    /// cleanly inside the notification card's rounded icon frame while enabling 100% zero-copy
    /// `Arc::clone` adoption into `TexturePixelMirror`.
    pub fn from_rgba8(width: u32, height: u32, rgba: &[u8], revision: u64) -> Option<Self> {
        Self::from_rgba8_inner(width, height, rgba, revision, true)
    }

    /// Adopt an owned tightly packed straight BGRA8 buffer directly (zero reallocation and zero
    /// RGB<->BGR swizzle), applying the concentric rounded-rect corner mask in-place.
    /// Rejects dimensions exceeding [`MAX_DECODED_ICON_EDGE`] to preserve icon-cache memory bounds.
    pub fn from_bgra8_owned(
        width: u32,
        height: u32,
        mut bgra: Vec<u8>,
        revision: u64,
    ) -> Option<Self> {
        if width == 0
            || height == 0
            || width > MAX_DECODED_ICON_EDGE
            || height > MAX_DECODED_ICON_EDGE
        {
            return None;
        }
        let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        if bgra.len() != expected {
            return None;
        }
        apply_rounded_rect_alpha_mask_bytes(
            &mut bgra,
            width,
            height,
            ICON_INNER_CORNER_RADIUS_RATIO,
        );
        Some(Self {
            width,
            height,
            bgra: Arc::new(bgra),
            revision,
        })
    }

    fn from_rgba8_inner(
        width: u32,
        height: u32,
        rgba: &[u8],
        revision: u64,
        apply_rounded_corners: bool,
    ) -> Option<Self> {
        if width == 0
            || height == 0
            || width > MAX_DECODED_ICON_EDGE
            || height > MAX_DECODED_ICON_EDGE
        {
            return None;
        }
        let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        if rgba.len() != expected {
            return None;
        }
        let mut bgra = Vec::with_capacity(expected);
        for px in rgba.as_chunks::<4>().0 {
            bgra.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
        if apply_rounded_corners {
            apply_rounded_rect_alpha_mask_bytes(
                &mut bgra,
                width,
                height,
                ICON_INNER_CORNER_RADIUS_RATIO,
            );
        }
        Some(Self {
            width,
            height,
            bgra: Arc::new(bgra),
            revision,
        })
    }

    /// Decode an encoded image blob (PNG/JPEG/BMP/ICO) into a bounded `AppIcon`.
    /// Oversized or non-square icons are center-cropped and downscaled cleanly so avatars
    /// never stretch and one application cannot bloat cache memory.
    pub fn decode_encoded(bytes: &[u8], max_edge: u32, revision: u64) -> Option<Self> {
        Self::decode_encoded_with_options(bytes, max_edge, false, revision)
    }

    /// Decode an encoded image blob into a bounded square `AppIcon`, applying either a smooth
    /// 1px anti-aliased circular alpha mask (`hint-crop="circle"`) or a concentric rounded-rect
    /// alpha mask matching the notification card's icon frame so full-bleed square images never
    /// poke out past the rounded corners of `icon_box`.
    pub fn decode_encoded_with_options(
        bytes: &[u8],
        max_edge: u32,
        circle_crop: bool,
        revision: u64,
    ) -> Option<Self> {
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_ICON_SOURCE_EDGE);
        limits.max_image_height = Some(MAX_ICON_SOURCE_EDGE);
        limits.max_alloc = Some(MAX_ICON_DECODE_ALLOC_BYTES);

        let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .ok()?;
        reader.limits(limits.clone());
        // Probe dimensions before full pixel allocation.
        let (pw, ph) = reader.into_dimensions().ok()?;
        if pw == 0 || ph == 0 || pw > MAX_ICON_SOURCE_EDGE || ph > MAX_ICON_SOURCE_EDGE {
            return None;
        }

        let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .ok()?;
        reader.limits(limits);
        let img = reader.decode().ok()?;
        let max_edge = max_edge.clamp(16, MAX_DECODED_ICON_EDGE);
        let (w, h) = (img.width(), img.height());
        if w == 0 || h == 0 {
            return None;
        }
        let target_edge = w.min(h).min(max_edge);
        let resized = if w != h || w > max_edge || h > max_edge {
            img.resize_to_fill(target_edge, target_edge, image::imageops::FilterType::Triangle)
        } else {
            img
        };
        let mut rgba = resized.to_rgba8();
        if circle_crop {
            apply_circle_alpha_mask(&mut rgba);
            // Circle crop is strictly inscribed inside the rounded-rect corner arc; skip redundant corner pass.
            Self::from_rgba8_inner(rgba.width(), rgba.height(), rgba.as_raw(), revision, false)
        } else {
            Self::from_rgba8_inner(rgba.width(), rgba.height(), rgba.as_raw(), revision, true)
        }
    }
}

/// Concentric inner corner radius ratio for notification icons inside `icon_box`.
///
/// `icon_box` uses radius `0.22 * box_w` with `icon_inset ≈ 6 / 184 * box_w`, giving an exact
/// concentric inner radius of `(0.22 * box_w - inset) / image_w ≈ 0.200` across all supported
/// resolutions (`256×96` through `2048×1024`). `0.202` stays strictly concentric inside the frame.
pub const ICON_INNER_CORNER_RADIUS_RATIO: f32 = 0.202;

/// Apply a crisp 1px anti-aliased rounded-rect alpha mask in-place across the 4 corner regions
/// of a tightly packed 4-byte-per-pixel RGBA8 or BGRA8 image (alpha at byte index `3`).
///
/// Existing transparency is preserved (`alpha * cov`); opaque pixels strictly outside the
/// rounded corner arc are zeroed completely (`[0, 0, 0, 0]`) so bilinear upscaling never bleeds
/// dark or colored corner fringes. Interior rows/columns and `qx <= 0 || qy <= 0` pixels are
/// skipped completely, and `sqrt()` runs only on the 1px anti-aliased corner arc.
pub(crate) fn apply_rounded_rect_alpha_mask_bytes(
    raw: &mut [u8],
    width: u32,
    height: u32,
    radius_ratio: f32,
) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || !radius_ratio.is_finite() || radius_ratio <= 0.0 {
        return;
    }
    let Some(expected) = w.checked_mul(h).and_then(|n| n.checked_mul(4)) else {
        return;
    };
    if raw.len() < expected {
        return;
    }
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let r = (w.min(h) as f32 * radius_ratio).clamp(0.0, cx.min(cy));
    if r <= 0.0 {
        return;
    }
    let r_ceil = (r.ceil() as usize).min(w / 2).min(h / 2);
    if r_ceil == 0 {
        return;
    }
    let inner_x = cx - r;
    let inner_y = cy - r;
    let r_outer = r + 0.85;
    let r_outer_sq = r_outer * r_outer;
    let r_inner = (r - 0.85).max(0.0);
    let r_inner_sq = r_inner * r_inner;
    let r_sq = r * r;
    const SUB: [f32; 4] = [-0.375, -0.125, 0.125, 0.375];

    let y_bands = [0..r_ceil, (h - r_ceil)..h];
    let x_bands = [0..r_ceil, (w - r_ceil)..w];
    for y_band in y_bands {
        for y in y_band {
            let py = y as f32 + 0.5;
            let qy = (py - cy).abs() - inner_y;
            if qy <= 0.0 {
                continue;
            }
            let qy2 = qy * qy;
            let row_off = y * w * 4;
            for x_band in &x_bands {
                for x in x_band.clone() {
                    let px = x as f32 + 0.5;
                    let qx = (px - cx).abs() - inner_x;
                    if qx <= 0.0 {
                        continue;
                    }
                    let d2 = qx * qx + qy2;
                    if d2 <= r_inner_sq {
                        continue;
                    }
                    let px_off = row_off + x * 4;
                    if d2 >= r_outer_sq {
                        raw[px_off..px_off + 4].fill(0);
                    } else {
                        let a = raw[px_off + 3];
                        if a > 0 {
                            let mut hits = 0.0_f32;
                            for &sy in &SUB {
                                let qy_s = (py + sy - cy).abs() - inner_y;
                                let qy_s_pos = qy_s.max(0.0);
                                let qy_s2 = qy_s_pos * qy_s_pos;
                                for &sx in &SUB {
                                    let qx_s = (px + sx - cx).abs() - inner_x;
                                    let qx_s_pos = qx_s.max(0.0);
                                    if qx_s_pos * qx_s_pos + qy_s2 <= r_sq {
                                        hits += 1.0;
                                    }
                                }
                            }
                            if hits == 0.0 {
                                raw[px_off..px_off + 4].fill(0);
                            } else {
                                let cov = hits * (1.0 / 16.0);
                                raw[px_off + 3] = (f32::from(a) * cov + 0.5) as u8;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Apply a crisp 1px anti-aliased circular alpha mask in-place for `hint-crop="circle"` avatars.
fn apply_circle_alpha_mask(img: &mut image::RgbaImage) {
    let w = img.width() as usize;
    let h = img.height() as usize;
    if w == 0 || h == 0 {
        return;
    }
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let r = cx.min(cy) - 0.5;
    let raw = img.as_mut();

    for y in 0..h {
        let dy = (y as f32 + 0.5) - cy;
        let row_off = y * w * 4;
        for x in 0..w {
            let dx = (x as f32 + 0.5) - cx;
            let dist = dx.hypot(dy);
            let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
            let px_off = row_off + x * 4;
            if cov <= 0.0 {
                raw[px_off..px_off + 4].fill(0);
            } else if cov < 1.0 {
                let a = (f32::from(raw[px_off + 3]) * cov + 0.5) as u8;
                raw[px_off + 3] = a;
            }
        }
    }
}

/// Bounded LRU cache of decoded application icons keyed by `app_id`.
///
/// Capacity defaults to 64 icons (plan Phase 1 limit). Evicted `app_id` keys are
/// returned so the renderer mirror can release their texture slots deterministically.
pub struct IconCache {
    capacity: usize,
    next_revision: u64,
    entries: HashMap<String, Arc<AppIcon>>,
    lru: VecDeque<String>,
}

/// Maximum decoded icon edge length in pixels (sharp 1:1 for the enlarged 172px icon box at
/// 1024x320 while keeping 64 cached icons <= 9 MiB total).
pub const MAX_DECODED_ICON_EDGE: u32 = 192;

impl IconCache {
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            next_revision: 1,
            entries: HashMap::with_capacity(capacity),
            lru: VecDeque::with_capacity(capacity),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Look up a cached icon and promote it to most-recently-used.
    pub fn get(&mut self, app_id: &str) -> Option<Arc<AppIcon>> {
        let icon = self.entries.get(app_id)?.clone();
        self.touch_lru(app_id);
        Some(icon)
    }

    /// Read-only lookup without mutating LRU ordering.
    pub fn peek(&self, app_id: &str) -> Option<&Arc<AppIcon>> {
        self.entries.get(app_id)
    }

    /// Insert or replace an application icon from encoded image bytes (PNG/JPEG/BMP/ICO).
    /// Returns `(inserted_icon, evicted_app_id)`.
    pub fn insert_encoded(
        &mut self,
        app_id: &str,
        encoded_bytes: &[u8],
    ) -> Option<(Arc<AppIcon>, Option<String>)> {
        self.insert_encoded_with_options(app_id, encoded_bytes, false)
    }

    /// Insert or replace an icon from encoded image bytes, optionally applying circular cropping.
    /// Returns `(inserted_icon, evicted_key)`.
    pub fn insert_encoded_with_options(
        &mut self,
        key: &str,
        encoded_bytes: &[u8],
        circle_crop: bool,
    ) -> Option<(Arc<AppIcon>, Option<String>)> {
        let rev = self.next_revision;
        let icon =
            AppIcon::decode_encoded_with_options(encoded_bytes, MAX_DECODED_ICON_EDGE, circle_crop, rev)?;
        self.next_revision = self.next_revision.wrapping_add(1).max(1);
        Some(self.insert_icon(key, icon))
    }

    /// Insert or replace a pre-decoded `AppIcon`. Returns `(stored_icon, evicted_app_id)`.
    pub fn insert_icon(
        &mut self,
        app_id: &str,
        mut icon: AppIcon,
    ) -> (Arc<AppIcon>, Option<String>) {
        if icon.revision == 0 {
            icon.revision = self.next_revision;
            self.next_revision = self.next_revision.wrapping_add(1).max(1);
        }
        let arc = Arc::new(icon);
        if self.entries.contains_key(app_id) {
            self.entries.insert(app_id.to_owned(), arc.clone());
            self.touch_lru(app_id);
            return (arc, None);
        }

        let mut evicted = None;
        if self.entries.len() >= self.capacity
            && let Some(oldest) = self.lru.pop_front()
        {
            self.entries.remove(&oldest);
            evicted = Some(oldest);
        }
        let key = app_id.to_owned();
        self.entries.insert(key.clone(), arc.clone());
        self.lru.push_back(key);
        (arc, evicted)
    }

    pub fn remove(&mut self, app_id: &str) -> bool {
        if self.entries.remove(app_id).is_some() {
            if let Some(pos) = self.lru.iter().position(|k| k == app_id) {
                self.lru.remove(pos);
            }
            true
        } else {
            false
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.lru.clear();
    }

    fn touch_lru(&mut self, app_id: &str) {
        if let Some(pos) = self.lru.iter().position(|k| k == app_id)
            && let Some(key) = self.lru.remove(pos)
        {
            self.lru.push_back(key);
        }
    }
}

/// Shared invisible/BiDi control filter used by both multi-line and single-line sanitizers.
#[inline]
fn is_unsafe_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{200B}'
            | '\u{200C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

/// Sanitize control characters and truncate `input` to at most `max_bytes` UTF-8 bytes
/// on a valid `char` boundary. Appends `"…"` (3 bytes) when truncated if `max_bytes >= 3`.
pub fn sanitize_and_truncate_utf8(input: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let mut cleaned = String::with_capacity(input.len().min(max_bytes));
    let mut prev_was_cr = false;
    let mut truncated = false;

    for ch in input.chars() {
        let mapped = match ch {
            '\r' => {
                prev_was_cr = true;
                Some('\n')
            }
            '\n' => {
                if prev_was_cr {
                    prev_was_cr = false;
                    None
                } else {
                    Some('\n')
                }
            }
            '\t' => {
                prev_was_cr = false;
                Some(' ')
            }
            c if c.is_control() => {
                prev_was_cr = false;
                None
            }
            c if is_unsafe_format_char(c) => {
                prev_was_cr = false;
                None
            }
            c => {
                prev_was_cr = false;
                Some(c)
            }
        };

        let Some(c) = mapped else {
            continue;
        };

        let ch_len = c.len_utf8();
        if cleaned.len() + ch_len > max_bytes {
            truncated = true;
            break;
        }
        cleaned.push(c);
    }

    let trimmed_end = cleaned.trim_end();
    if trimmed_end.len() < cleaned.len() {
        cleaned.truncate(trimmed_end.len());
    }

    if truncated && max_bytes >= 3 {
        const ELLIPSIS: &str = "…";
        while cleaned.len() + ELLIPSIS.len() > max_bytes {
            if cleaned.pop().is_none() {
                break;
            }
        }
        let trimmed = cleaned.trim_end().len();
        cleaned.truncate(trimmed);
        if cleaned.len() + ELLIPSIS.len() <= max_bytes {
            cleaned.push_str(ELLIPSIS);
        }
    }

    cleaned
}

/// Sanitize a single-line field (app name or title) by stripping unsafe controls and
/// collapsing whitespace/newlines into single ASCII spaces in one allocation.
pub fn sanitize_single_line(input: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(input.len().min(max_bytes));
    let mut pending_space = false;
    let mut truncated = false;

    for ch in input.chars() {
        if is_unsafe_format_char(ch) || matches!(ch, '\u{200D}' | '\u{2800}' | '\u{3164}') {
            continue;
        }
        if ch == '\r' || ch == '\n' || ch == '\t' || ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }

        let extra = usize::from(pending_space) + ch.len_utf8();
        if out.len() + extra > max_bytes {
            truncated = true;
            break;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }

    if truncated && max_bytes >= 3 {
        const ELLIPSIS: &str = "…";
        while out.len() + ELLIPSIS.len() > max_bytes {
            if out.pop().is_none() {
                break;
            }
        }
        let trimmed = out.trim_end().len();
        out.truncate(trimmed);
        if out.len() + ELLIPSIS.len() <= max_bytes {
            out.push_str(ELLIPSIS);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_notification_title_and_body() {
        let n = Notification {
            id: NotificationId(42),
            app_id: "com.discord".into(),
            app_name: "Discord".into(),
            title: "Secret Title".into(),
            body: "Top secret message body".into(),
            created_at: SystemTime::UNIX_EPOCH,
            icon_key: None,
        };
        let dbg = format!("{n:?}");
        assert!(!dbg.contains("Secret Title"));
        assert!(!dbg.contains("Top secret message body"));
        assert!(dbg.contains("title_bytes"));
        assert!(dbg.contains("body_bytes"));
    }

    #[test]
    fn utf8_truncation_respects_multibyte_boundaries() {
        let emojis = "🚀🎉✨🔥💬"; // 20 bytes
        let out = sanitize_and_truncate_utf8(emojis, 11);
        assert!(out.len() <= 11);
        assert!(out.ends_with('…'));
        assert_eq!(out, "🚀🎉…");
    }

    #[test]
    fn icon_cache_enforces_lru_capacity_and_evicts() {
        let mut cache = IconCache::new(2);
        let px = [255u8; 16]; // 2x2 RGBA8
        let (_, ev0) = cache.insert_icon("a", AppIcon::from_rgba8(2, 2, &px, 0).unwrap());
        let (_, ev1) = cache.insert_icon("b", AppIcon::from_rgba8(2, 2, &px, 0).unwrap());
        assert!(ev0.is_none() && ev1.is_none());
        // Touch "a" so "b" becomes LRU.
        assert!(cache.get("a").is_some());
        let (_, ev2) = cache.insert_icon("c", AppIcon::from_rgba8(2, 2, &px, 0).unwrap());
        assert_eq!(ev2.as_deref(), Some("b"));
        assert_eq!(cache.len(), 2);
        assert!(cache.peek("b").is_none());
    }

    #[test]
    fn decode_encoded_with_options_center_crops_and_masks_circle() {
        // 64x32 non-square image -> center-cropped to 32x32 with circular alpha mask.
        let img = image::RgbaImage::from_pixel(64, 32, image::Rgba([200, 120, 40, 255]));
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode png");

        let icon = AppIcon::decode_encoded_with_options(&png, 192, true, 1).expect("decode");
        assert_eq!((icon.width, icon.height), (32, 32));
        // Outer corner (0, 0) must be fully transparent (BGRA [0, 0, 0, 0]).
        assert_eq!(&icon.bgra[0..4], &[0, 0, 0, 0]);
        // Center pixel (16, 16) must remain fully opaque with BGRA channel order [40, 120, 200, 255].
        let center_off = (16 * 32 + 16) * 4;
        assert_eq!(&icon.bgra[center_off..center_off + 4], &[40, 120, 200, 255]);
    }

    #[test]
    fn decode_encoded_applies_concentric_rounded_corners_to_full_bleed_square_icons() {
        let img = image::RgbaImage::from_pixel(128, 128, image::Rgba([220, 90, 60, 255]));
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode png");

        let icon = AppIcon::decode_encoded(&png, 192, 1).expect("decode");
        assert_eq!((icon.width, icon.height), (128, 128));
        // All 4 sharp outer corners must be fully cleared [0, 0, 0, 0].
        for (x, y) in [(0usize, 0usize), (127, 0), (0, 127), (127, 127)] {
            let off = (y * 128 + x) * 4;
            assert_eq!(&icon.bgra[off..off + 4], &[0, 0, 0, 0], "corner ({x},{y}) not masked");
        }
        // Straight edge midpoints and center must remain 100% opaque.
        for (x, y) in [(64usize, 0usize), (64, 127), (0, 64), (127, 64), (64, 64)] {
            let off = (y * 128 + x) * 4;
            assert_eq!(icon.bgra[off + 3], 255, "edge/center ({x},{y}) should stay opaque");
        }
        // `AppIcon::from_rgba8` also masks opaque corners in-place so zero-copy upload holds universally.
        let raw_sq = vec![255u8; 128 * 128 * 4];
        let raw_icon = AppIcon::from_rgba8(128, 128, &raw_sq, 2).expect("from_rgba8");
        assert_eq!(&raw_icon.bgra[0..4], &[0, 0, 0, 0]);
        assert_eq!(raw_icon.bgra[(64 * 128 + 64) * 4 + 3], 255);
    }
}
