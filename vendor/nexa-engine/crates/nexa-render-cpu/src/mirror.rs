//! Persistent BGRA pixel mirror keyed by generational
//! [`nexa_render_core::TextureHandle`] (R3 TRACK A, Design Contract v4.6).
//!
//! Pixels never live in `nexa-render-core`; they travel through
//! [`TextureEvent`] payloads and are materialized here. Storage grows only
//! when events are applied — rendering borrows immutably and never allocates.
//!
//! Keying is `(index, generation)`, so a stale region event for a removed or
//! recycled slot can never touch the newer occupant's pixels.

use std::collections::HashMap;
use std::sync::Arc;

use nexa_render_core::{TextureEvent, TextureFormat, TextureHandle, TextureMeta, TextureRegion};

/// Bytes per pixel of a mirror-storable format; `None` = formats with no
/// packed per-pixel interpretation on the CPU path (NV12 planes), whose
/// regional patches are skipped with a log-once diagnostic.
const fn bytes_per_pixel(format: TextureFormat) -> Option<u32> {
    match format {
        TextureFormat::Bgra8UnormSrgb | TextureFormat::Bgra8Unorm | TextureFormat::Rgba8Unorm => {
            Some(4)
        }
        TextureFormat::R8Unorm => Some(1),
        TextureFormat::Nv12 => None,
    }
}

struct MirrorSlot {
    meta: TextureMeta,
    data: Arc<Vec<u8>>,
}

/// Persistent BGRA byte mirror keyed by generational texture handles.
///
/// `Upload` inserts the producer's `Arc` bytes zero-copy; `UploadRegion`
/// bounds-checks and patches in place (`Arc::make_mut` copies once if the
/// producer still shares the buffer); `Remove` frees the slot.
pub struct TexturePixelMirror {
    slots: HashMap<(u32, u32), MirrorSlot>,
    orphan_regions: u32,
    orphan_logged: bool,
}

/// Read-only memory diagnostics for [`TexturePixelMirror`] storage,
/// produced by [`TexturePixelMirror::memory_metrics`].
///
/// This is a cold diagnostic: the scan can take O(map capacity) time, even
/// when few slots are occupied. It is for tooling/inspection only — never per-frame,
/// never from the render or clock path.
///
/// All byte fields are REFERENCE sums: every occupied slot contributes its
/// payload's own `len` and `Vec::capacity` exactly once, even when several
/// slots alias the same heap buffer. When a slot's payload `Arc` is still
/// shared with the extractor upload cache, those reference bytes are the
/// same allocation the cache owns — NOT new mirror-owned memory. The sums
/// deliberately do NOT deduplicate aliased buffers (two slots sharing one
/// buffer contribute its bytes twice), because from inside the mirror a
/// reference count cannot attribute ownership. No raw addresses are exposed.
///
/// These fields describe map occupancy and payload references, not total heap
/// storage. Map backing bytes, `Arc` control blocks and allocator overhead are
/// deliberately unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MirrorMemoryMetrics {
    /// Number of occupied mirror slots (stored `(index, generation)` keys).
    pub occupied_slots: usize,

    /// Logical ENTRY capacity of the slot map (`HashMap::capacity()`): how
    /// many entries fit before the map reallocates. This is a count of
    /// entries, never bytes — the map's backing allocation size, allocator
    /// overhead and process RSS are not observable from inside this API and
    /// are deliberately not estimated here.
    pub slot_map_capacity_entries: usize,

    /// Sum of live payload reference lengths (slice `len`) in bytes across
    /// occupied slots. Reference semantics: see the struct documentation.
    pub payload_reference_len_bytes: usize,

    /// Sum of payload reference `Vec::capacity()` in bytes across occupied
    /// slots. Reference semantics: see the struct documentation.
    pub payload_reference_capacity_bytes: usize,

    /// Number of occupied slots whose payload `Arc` has `strong_count > 1`.
    /// A shared count proves the buffer is co-owned, but it does NOT
    /// identify the other holder (extractor cache, in-flight event, …) and
    /// does NOT deduplicate memory. Zero-copy aliasing is this mirror's
    /// intended design, so this count is descriptive, not a leak signal.
    pub shared_payload_references: usize,
}

impl TexturePixelMirror {
    pub fn new() -> Self {
        Self {
            slots: HashMap::new(),
            orphan_regions: 0,
            orphan_logged: false,
        }
    }

    /// Apply texture events in producer-causal order.
    pub fn apply(&mut self, events: &[nexa_render_core::TextureEvent]) {
        for event in events {
            match *event {
                TextureEvent::Upload {
                    texture,
                    format,
                    width,
                    height,
                    opaque,
                    ref data,
                } => {
                    self.slots.insert(
                        (texture.index, texture.generation),
                        MirrorSlot {
                            meta: TextureMeta {
                                format,
                                width,
                                height,
                                opaque,
                            },
                            data: data.clone(),
                        },
                    );
                }
                TextureEvent::UploadRegion {
                    texture,
                    ref region,
                    ref data,
                    ..
                } => {
                    // Region metadata is a no-op (matching core): patching goes
                    // by the stored surface's own geometry and stride.
                    self.apply_region(texture, *region, data);
                }
                TextureEvent::Remove(texture) => {
                    self.slots.remove(&(texture.index, texture.generation));
                }
                // NV12 plane events carry YUV planes. The CPU mirror converts
                // non-empty planes to packed BGRA pixels and stores them as
                // a standard Bgra8Unorm texture so paint.rs can blit them.
                TextureEvent::UploadNv12 {
                    texture,
                    width,
                    height,
                    yuv_range,
                    color_matrix,
                    ref y,
                    ref uv,
                    ..
                } => {
                    if !y.is_empty() && !uv.is_empty() {
                        self.apply_nv12(texture, width, height, yuv_range, color_matrix, y, uv);
                    }
                }
            }
        }
    }

    fn apply_nv12(
        &mut self,
        texture: TextureHandle,
        width: u32,
        height: u32,
        yuv_range: nexa_render_core::YuvRange,
        color_matrix: nexa_render_core::ColorMatrix,
        y: &[u8],
        uv: &[u8],
    ) {
        let (yw, yh) = (width as usize, height as usize);
        let needed = yw * yh * 4;
        if y.len() < yw * yh || uv.len() < yw * (yh / 2) {
            return;
        }

        let (y_off, y_scale, uv_scale) = match yuv_range {
            nexa_render_core::YuvRange::Full => (0.0f32, 1.0f32, 1.0f32),
            nexa_render_core::YuvRange::Limited => {
                (16.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0)
            }
        };

        // Reuse existing allocation if available to avoid per-frame allocation.
        let mut data_arc = if let Some(slot) = self.slots.get_mut(&(texture.index, texture.generation)) {
            if slot.meta.width == width && slot.meta.height == height {
                let mut data = std::mem::take(&mut slot.data);
                Arc::make_mut(&mut data).resize(needed, 0);
                data
            } else {
                Arc::new(vec![0u8; needed])
            }
        } else {
            Arc::new(vec![0u8; needed])
        };

        {
            let bgra = Arc::make_mut(&mut data_arc);
            for py in 0..yh {
                let y_row = py * yw;
                let uv_row = (py / 2) * yw;
                for px in 0..yw {
                    let y_sample = y[y_row + px];
                    let uv_idx = uv_row + (px & !1);
                    let u_sample = uv[uv_idx];
                    let v_sample = uv[uv_idx + 1];

                    let yn = (y_sample as f32 / 255.0 - y_off) * y_scale;
                    let un = (u_sample as f32 / 255.0 - 0.5) * uv_scale;
                    let vn = (v_sample as f32 / 255.0 - 0.5) * uv_scale;

                    let (r, g, b) = match color_matrix {
                        nexa_render_core::ColorMatrix::Bt601 => {
                            (yn + 1.402 * vn, yn - 0.344 * un - 0.714 * vn, yn + 1.772 * un)
                        }
                        _ => {
                            (yn + 1.5748 * vn, yn - 0.1873 * un - 0.4681 * vn, yn + 1.8556 * un)
                        }
                    };

                    let pixel = (y_row + px) * 4;
                    bgra[pixel] = (b.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    bgra[pixel + 1] = (g.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    bgra[pixel + 2] = (r.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    bgra[pixel + 3] = 0xFF;
                }
            }
        }

        self.slots.insert(
            (texture.index, texture.generation),
            MirrorSlot {
                meta: TextureMeta {
                    format: TextureFormat::Bgra8Unorm,
                    width,
                    height,
                    opaque: true,
                },
                data: data_arc,
            },
        );
    }

    fn apply_region(&mut self, texture: TextureHandle, region: TextureRegion, data: &[u8]) {
        let Some(slot) = self.slots.get_mut(&(texture.index, texture.generation)) else {
            // Orphan (unknown/dead generation): skip, count saturating, log
            // once. Diagnostic only — triggers nothing.
            self.note_orphan();
            return;
        };
        let Some(bpp) = bytes_per_pixel(slot.meta.format) else {
            self.log_once("upload region for plane-format texture skipped (no packed CPU layout)");
            return;
        };
        let bpp_usize = bpp as usize;
        let row_len = region.width as usize * bpp_usize;
        let needed = row_len * region.height as usize;
        if needed != data.len() {
            self.log_once("upload region payload length does not match region geometry");
            return;
        }
        // Bounds check against BOTH the declared surface and the actual stored
        // bytes so an undersized upload can never panic here.
        let surface_w = slot.meta.width as usize;
        let dst_row_stride = surface_w * bpp_usize;
        let dst_start = (region.y as usize * dst_row_stride) + region.x as usize * bpp_usize;
        let declared_end_x = (region.x + region.width) as usize <= surface_w;
        let declared_end_y = (region.y + region.height) as usize <= slot.meta.height as usize;
        if !declared_end_x || !declared_end_y {
            self.log_once("upload region extends past the declared surface bounds");
            return;
        }
        let bytes = Arc::make_mut(&mut slot.data);
        if dst_start + needed > bytes.len() {
            self.log_once("upload region extends past the stored pixel payload");
            return;
        }
        for row in 0..region.height as usize {
            let dst = dst_start + row * dst_row_stride;
            let src = row * row_len;
            bytes[dst..dst + row_len].copy_from_slice(&data[src..src + row_len]);
        }
    }

    fn note_orphan(&mut self) {
        self.orphan_regions = self.orphan_regions.saturating_add(1);
        self.log_once("orphan texture region skipped (unknown/dead handle generation)");
    }

    fn log_once(&mut self, message: &str) {
        if !self.orphan_logged {
            self.orphan_logged = true;
            eprintln!("[nexa-render-cpu] {message}");
        }
    }

    /// Resolve a live generational handle to its packed pixel bytes + metadata.
    pub fn resolve(&self, t: nexa_render_core::TextureHandle) -> Option<(&[u8], TextureMeta)> {
        let slot = self.slots.get(&(t.index, t.generation))?;
        Some((&slot.data[..], slot.meta))
    }

    /// Count of regional-patch events skipped because their handle generation
    /// was unknown or dead at application time (diagnostic counter).
    pub const fn orphan_regions(&self) -> u32 {
        self.orphan_regions
    }

    /// Read-only memory diagnostics of this mirror's storage (cold path).
    ///
    /// O(map capacity) in the worst case: sums each payload's reference `len` and
    /// `Vec::capacity` bytes and counts slots whose payload `Arc` is still
    /// co-owned. Borrows immutably — it never clones, allocates, locks,
    /// copy-on-writes or mutates a slot, and it consumes no events. See
    /// [`MirrorMemoryMetrics`] for the reference (non-unique-heap)
    /// semantics of the byte sums.
    #[must_use]
    pub fn memory_metrics(&self) -> MirrorMemoryMetrics {
        let mut metrics = MirrorMemoryMetrics {
            occupied_slots: self.slots.len(),
            slot_map_capacity_entries: self.slots.capacity(),
            payload_reference_len_bytes: 0,
            payload_reference_capacity_bytes: 0,
            shared_payload_references: 0,
        };
        for slot in self.slots.values() {
            metrics.payload_reference_len_bytes += slot.data.len();
            metrics.payload_reference_capacity_bytes += slot.data.capacity();
            if Arc::strong_count(&slot.data) > 1 {
                metrics.shared_payload_references += 1;
            }
        }
        metrics
    }
}

#[cfg(test)]
mod tests {
    use super::TexturePixelMirror;
    use nexa_render_core::{TextureEvent, TextureFormat, TextureHandle, TextureRegion};

    fn handle(index: u32, generation: u32) -> TextureHandle {
        TextureHandle { index, generation }
    }

    fn upload_event(index: u32, generation: u32, w: u32, h: u32) -> TextureEvent {
        TextureEvent::Upload {
            texture: handle(index, generation),
            format: TextureFormat::Bgra8UnormSrgb,
            width: w,
            height: h,
            opaque: false,
            data: std::sync::Arc::new(vec![0u8; (w * h * 4) as usize]),
        }
    }

    #[test]
    fn upload_region_remove_roundtrip_patches_exactly_the_region() {
        let mut mirror = TexturePixelMirror::new();
        // 4x2 surface, 32 bytes.
        let mut payload = vec![0u8; 32];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = i as u8;
        }
        mirror.apply(&[TextureEvent::Upload {
            texture: handle(1, 0),
            format: TextureFormat::Bgra8UnormSrgb,
            width: 4,
            height: 2,
            opaque: false,
            data: std::sync::Arc::new(payload),
        }]);
        let (bytes, meta) = mirror.resolve(handle(1, 0)).expect("live after upload");
        assert_eq!((meta.width, meta.height), (4, 2));
        assert_eq!(bytes.len(), 32);

        // Patch the 2x1 region at (1, 0).
        mirror.apply(&[TextureEvent::UploadRegion {
            texture: handle(1, 0),
            format: TextureFormat::Bgra8UnormSrgb,
            region: TextureRegion {
                x: 1,
                y: 0,
                width: 2,
                height: 1,
            },
            data: vec![0xAA, 0xBB, 0xCC, 0xDD, 0x11, 0x22, 0x33, 0x44],
        }]);
        let (bytes, _) = mirror.resolve(handle(1, 0)).expect("still live");
        // Row 0: untouched, patched pair, untouched.
        assert_eq!(
            &bytes[0..16],
            &[
                0, 1, 2, 3, 0xAA, 0xBB, 0xCC, 0xDD, 0x11, 0x22, 0x33, 0x44, 12, 13, 14, 15
            ]
        );
        // Row 1 completely untouched.
        assert_eq!(&bytes[16..32], &(16..32).collect::<Vec<u8>>()[..]);

        // Remove frees the slot; stale generations stop resolving.
        mirror.apply(&[TextureEvent::Remove(handle(1, 0))]);
        assert!(mirror.resolve(handle(1, 0)).is_none());
        assert_eq!(mirror.orphan_regions(), 0);
    }

    #[test]
    fn orphan_region_skips_without_panic_and_counts_saturating() {
        let mut mirror = TexturePixelMirror::new();
        // Unknown handle entirely.
        mirror.apply(&[TextureEvent::UploadRegion {
            texture: handle(7, 3),
            format: TextureFormat::Bgra8UnormSrgb,
            region: TextureRegion {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            data: vec![0; 4],
        }]);
        assert_eq!(mirror.orphan_regions(), 1);

        // Dead generation after removal also counts as orphan and must not
        // resurrect anything.
        mirror.apply(&[upload_event(2, 0, 2, 2)]);
        mirror.apply(&[TextureEvent::Remove(handle(2, 0))]);
        mirror.apply(&[TextureEvent::UploadRegion {
            texture: handle(2, 0),
            format: TextureFormat::Bgra8UnormSrgb,
            region: TextureRegion {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            data: vec![0; 4],
        }]);
        assert_eq!(mirror.orphan_regions(), 2);
        assert!(mirror.resolve(handle(2, 0)).is_none());

        // A newer occupant under the same index is never touched by the old
        // generation's region event.
        mirror.apply(&[upload_event(2, 1, 2, 2)]);
        mirror.apply(&[TextureEvent::UploadRegion {
            texture: handle(2, 0),
            format: TextureFormat::Bgra8UnormSrgb,
            region: TextureRegion {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
            data: vec![0xFF; 16],
        }]);
        assert_eq!(mirror.orphan_regions(), 3);
        let (bytes, _) = mirror.resolve(handle(2, 1)).expect("newer occupant intact");
        assert!(bytes.iter().all(|&b| b == 0));
    }

    #[test]
    fn remove_frees_and_recycled_generation_is_independent() {
        let mut mirror = TexturePixelMirror::new();
        mirror.apply(&[upload_event(5, 0, 1, 1)]);
        assert!(mirror.resolve(handle(5, 0)).is_some());
        mirror.apply(&[TextureEvent::Remove(handle(5, 0))]);
        assert!(mirror.resolve(handle(5, 0)).is_none());
        // Slot recycled at a new generation resolves independently.
        mirror.apply(&[upload_event(5, 1, 3, 3)]);
        let (_, meta) = mirror.resolve(handle(5, 1)).expect("recycled slot");
        assert_eq!((meta.width, meta.height), (3, 3));
    }

    #[test]
    fn undersized_upload_still_resolves_but_blit_safe_guards_apply() {
        // The mirror inserts Uploads verbatim (zero-copy contract); length
        // safety against the declared surface belongs to the raster guard.
        let mut mirror = TexturePixelMirror::new();
        mirror.apply(&[TextureEvent::Upload {
            texture: handle(3, 0),
            format: TextureFormat::Bgra8UnormSrgb,
            width: 4,
            height: 4,
            opaque: false,
            data: std::sync::Arc::new(vec![0u8; 10]), // short payload
        }]);
        let (bytes, meta) = mirror.resolve(handle(3, 0)).expect("inserted verbatim");
        assert_eq!(meta.width * meta.height * 4, 64);
        assert_eq!(bytes.len(), 10);
    }

    #[test]
    fn full_upload_resolves_the_exact_payload() {
        let mut mirror = TexturePixelMirror::new();
        let payload: Vec<u8> = (0..32).map(|value| value * 3).collect();
        mirror.apply(&[TextureEvent::Upload {
            texture: handle(11, 2),
            format: TextureFormat::Bgra8UnormSrgb,
            width: 4,
            height: 2,
            opaque: true,
            data: std::sync::Arc::new(payload.clone()),
        }]);

        let (bytes, meta) = mirror.resolve(handle(11, 2)).expect("full upload is live");
        assert_eq!((meta.width, meta.height, meta.opaque), (4, 2, true));
        assert_eq!(bytes, payload.as_slice());
    }

    #[test]
    fn apply_region_changes_only_the_declared_subregion() {
        let mut mirror = TexturePixelMirror::new();
        let payload: Vec<u8> = (0..48).collect();
        mirror.apply(&[TextureEvent::Upload {
            texture: handle(12, 0),
            format: TextureFormat::Bgra8UnormSrgb,
            width: 4,
            height: 3,
            opaque: false,
            data: std::sync::Arc::new(payload.clone()),
        }]);

        let region = TextureRegion {
            x: 1,
            y: 1,
            width: 2,
            height: 2,
        };
        let patch = vec![
            0xA0, 0xA1, 0xA2, 0xA3, 0xB0, 0xB1, 0xB2, 0xB3, 0xC0, 0xC1, 0xC2, 0xC3, 0xD0, 0xD1,
            0xD2, 0xD3,
        ];
        mirror.apply(&[TextureEvent::UploadRegion {
            texture: handle(12, 0),
            format: TextureFormat::Bgra8UnormSrgb,
            region,
            data: patch.clone(),
        }]);

        let (bytes, _) = mirror.resolve(handle(12, 0)).expect("texture remains live");
        // Patch geometry: 4x3 BGRA (4 B/px). Region (x=1,y=1,w=2,h=2) covers
        // pixels (1,1),(2,1),(1,2),(2,2) => byte ranges 20..28 and 36..44.
        assert_eq!(&bytes[0..20], &payload[0..20]);
        assert_eq!(&bytes[20..28], &patch[0..8]);
        assert_eq!(&bytes[28..36], &payload[28..36]);
        assert_eq!(&bytes[36..44], &patch[8..16]);
        assert_eq!(&bytes[44..48], &payload[44..48]);
    }

    #[test]
    fn repeated_regions_use_event_order_and_stale_handles_are_ignored() {
        let mut mirror = TexturePixelMirror::new();
        mirror.apply(&[upload_event(13, 1, 2, 2)]);

        let region = TextureRegion {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        mirror.apply(&[TextureEvent::UploadRegion {
            texture: handle(13, 1),
            format: TextureFormat::Bgra8UnormSrgb,
            region,
            data: vec![1, 2, 3, 4],
        }]);
        mirror.apply(&[TextureEvent::UploadRegion {
            texture: handle(13, 1),
            format: TextureFormat::Bgra8UnormSrgb,
            region,
            data: vec![5, 6, 7, 8],
        }]);

        // A region for an older generation cannot mutate the newer occupant,
        // even when it arrives after the newer full upload.
        mirror.apply(&[TextureEvent::UploadRegion {
            texture: handle(13, 0),
            format: TextureFormat::Bgra8UnormSrgb,
            region,
            data: vec![0xFF; 4],
        }]);

        let (bytes, _) = mirror
            .resolve(handle(13, 1))
            .expect("current generation remains live");
        assert_eq!(&bytes[0..4], &[5, 6, 7, 8]);
        assert!(bytes[4..].iter().all(|&byte| byte == 0));
        assert_eq!(mirror.orphan_regions(), 1);
    }

    #[test]
    fn upload_nv12_converts_to_bgra_and_resolves() {
        use nexa_render_core::{ColorMatrix, Nv12FilterHint, YuvRange};

        let mut mirror = TexturePixelMirror::new();
        // 2x2 NV12: 4 Y samples, 2 UV samples (U, V interleaved).
        // Y = [255, 255, 255, 255], UV = [128, 128] -> Full-range white.
        let y = std::sync::Arc::new(vec![255, 255, 255, 255]);
        let uv = std::sync::Arc::new(vec![128, 128]);

        mirror.apply(&[TextureEvent::UploadNv12 {
            texture: handle(42, 0),
            width: 2,
            height: 2,
            yuv_range: YuvRange::Full,
            color_matrix: ColorMatrix::Bt709,
            y,
            uv,
            dst_width: 2,
            dst_height: 2,
            filter: Nv12FilterHint::Bilinear,
        }]);

        let (bytes, meta) = mirror.resolve(handle(42, 0)).expect("NV12 slot live after upload");
        assert_eq!((meta.width, meta.height), (2, 2));
        assert_eq!(meta.format, TextureFormat::Bgra8Unorm);
        assert!(meta.opaque);
        assert_eq!(bytes.len(), 16);

        // With Y=255, U=128, V=128 Full-range, RGB should be 255, 255, 255, Alpha=255.
        // Each pixel is [B, G, R, A] -> [255, 255, 255, 255].
        let (chunks, remainder) = bytes.as_chunks::<4>();
        debug_assert!(remainder.is_empty());
        for px in chunks {
            assert_eq!(px[0], 255); // B
            assert_eq!(px[1], 255); // G
            assert_eq!(px[2], 255); // R
            assert_eq!(px[3], 255); // A
        }
    }

    #[test]
    fn storage_metrics_empty_mirror_is_zeroed() {
        let mirror = TexturePixelMirror::new();
        let metrics = mirror.memory_metrics();
        // `MirrorMemoryMetrics` is an aggregate `Copy` type: the original
        // stays usable after a plain copy (this fails to compile if `Copy`
        // is ever dropped).
        let copied = metrics;
        assert_eq!(copied.occupied_slots, 0);
        assert_eq!(copied.payload_reference_len_bytes, 0);
        assert_eq!(copied.payload_reference_capacity_bytes, 0);
        assert_eq!(copied.shared_payload_references, 0);
        assert_eq!(metrics, copied);
    }

    #[test]
    fn storage_metrics_upload_then_remove_retains_map_entry_capacity() {
        let mut mirror = TexturePixelMirror::new();
        // Known-capacity oracle: reserve keeps the source Vec's capacity
        // distinct from its len, so both sums are independently observable.
        let mut payload = vec![7u8; 24];
        payload.reserve_exact(24);
        let (expected_len, expected_capacity) = (payload.len(), payload.capacity());
        assert!(expected_capacity > expected_len);

        mirror.apply(&[TextureEvent::Upload {
            texture: handle(21, 0),
            format: TextureFormat::Bgra8UnormSrgb,
            width: 2,
            height: 3,
            opaque: false,
            data: std::sync::Arc::new(payload),
        }]);
        let occupied = mirror.memory_metrics();
        assert_eq!(occupied.occupied_slots, 1);
        // Logical entry capacity only: at least the occupied count, never an
        // exact stdlib bucket count.
        assert!(occupied.slot_map_capacity_entries >= 1);
        // Reference sums match the source Vec's own len/capacity.
        assert_eq!(occupied.payload_reference_len_bytes, expected_len);
        assert_eq!(
            occupied.payload_reference_capacity_bytes,
            expected_capacity
        );
        // The event temporary is gone: the mirror holds the sole reference.
        assert_eq!(occupied.shared_payload_references, 0);

        // Remove frees the slot; the map's entry capacity is retained.
        mirror.apply(&[TextureEvent::Remove(handle(21, 0))]);
        let freed = mirror.memory_metrics();
        assert_eq!(freed.occupied_slots, 0);
        assert_eq!(freed.payload_reference_len_bytes, 0);
        assert_eq!(freed.payload_reference_capacity_bytes, 0);
        assert_eq!(freed.shared_payload_references, 0);
        assert!(
            freed.slot_map_capacity_entries >= occupied.slot_map_capacity_entries,
            "remove must not shrink the retained entry capacity"
        );
    }

    #[test]
    fn storage_metrics_shared_alias_counts_references_not_unique_heap() {
        // Extractor-alias shape: one payload Arc uploaded under two handles,
        // so two slots genuinely coexist sharing the same heap buffer. The
        // Arc clones below exist only to build this alias oracle.
        let mut payload = vec![9u8; 16];
        payload.reserve_exact(16);
        let (expected_len, expected_capacity) = (payload.len(), payload.capacity());
        assert!(expected_capacity > expected_len);
        let shared = std::sync::Arc::new(payload);

        let mut mirror = TexturePixelMirror::new();
        mirror.apply(&[
            TextureEvent::Upload {
                texture: handle(31, 0),
                format: TextureFormat::Bgra8UnormSrgb,
                width: 2,
                height: 2,
                opaque: false,
                data: shared.clone(),
            },
            TextureEvent::Upload {
                texture: handle(32, 0),
                format: TextureFormat::Bgra8UnormSrgb,
                width: 2,
                height: 2,
                opaque: false,
                data: shared.clone(),
            },
        ]);
        // This test's binding plus the two mirror slots = three references.
        let strong_before = std::sync::Arc::strong_count(&shared);
        assert_eq!(strong_before, 3);

        let (bytes_before, _) = mirror.resolve(handle(31, 0)).expect("31 live before scan");
        let ptr_before = bytes_before.as_ptr();
        let metrics = mirror.memory_metrics();

        // REFERENCE sums, not unique-heap bytes: one shared 16-byte buffer is
        // counted once per referencing slot (2x), never deduplicated to 1x.
        assert_eq!(metrics.occupied_slots, 2);
        assert!(metrics.slot_map_capacity_entries >= 2);
        assert_eq!(metrics.payload_reference_len_bytes, 2 * expected_len);
        assert_eq!(metrics.payload_reference_capacity_bytes, 2 * expected_capacity);
        // Both slots see strong_count > 1, so both are counted as shared.
        assert_eq!(metrics.shared_payload_references, 2);

        // The cold scan changed nothing observable: refcount, payload pointer
        // and content are identical, both handles still resolve, and no
        // event state changed.
        assert_eq!(std::sync::Arc::strong_count(&shared), strong_before);
        let (bytes_after, _) = mirror.resolve(handle(31, 0)).expect("31 live after scan");
        assert_eq!(bytes_after.as_ptr(), ptr_before);
        assert_eq!(bytes_after, bytes_before);
        let (bytes_second, _) = mirror.resolve(handle(32, 0)).expect("32 live after scan");
        assert_eq!(bytes_second.as_ptr(), ptr_before);
        assert_eq!(bytes_second, &shared[..]);
        assert_eq!(mirror.orphan_regions(), 0);
    }
}
