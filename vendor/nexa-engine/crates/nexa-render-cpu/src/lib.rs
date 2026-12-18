//! nexa-render-cpu — the CPU (softbuffer) presentation backend for NexaEngine.
//!
//! R3 extraction (Design Contract v4.2): moved verbatim from
//! `src/engine/rendering/backend/cpu.rs`. Softbuffer lifecycle ownership,
//! damage/full presentation, frame capture, GDI flush and vblank pacing live
//! here; window-handle types come from `nexa-render-core` (never wgpu).
//! No algorithm or rendering-policy changes were made during the move.

use std::num::NonZeroU32;
use std::sync::Arc;

use winit::window::Window;

pub mod mirror;

mod paint;
// ponytail: provisional text raster, final home decided at R4
mod text_raster;

pub use mirror::TexturePixelMirror;
pub use paint::{FrameTarget, render_frame, render_frame_cached, render_frame_with_background};
pub use text_raster::PreparedText;

// Shared with the engine's immediate TextRect compatibility surface. No
// retained painter, framebuffer or font-cache ownership crosses this seam.
#[doc(hidden)]
pub use paint::blend_linear_pixel;
#[doc(hidden)]
pub use text_raster::render_glyph;

/// Softbuffer construction target that works off the window's owner thread.
///
/// When pre-captured raw handles are supplied (frame-thread bring-up, where
/// winit refuses to hand out window handles), they are served directly from
/// the captured values; otherwise construction delegates to the live window,
/// preserving exact behavior for main-thread callers.
/// Public only because [`CpuRenderer::render_frame`] carries it in its
/// buffer signature; construction stays engine-internal.
#[derive(Clone)]
pub struct CpuSurfaceTarget {
    window: Arc<Window>,
    raw: Option<nexa_render_core::SurfaceBinding>,
}

impl CpuSurfaceTarget {
    pub const fn from_window(window: Arc<Window>) -> Self {
        Self { window, raw: None }
    }

    pub const fn with_raw(
        window: Arc<Window>,
        raw: Option<nexa_render_core::SurfaceBinding>,
    ) -> Self {
        Self { window, raw }
    }
}

impl raw_window_handle::HasWindowHandle for CpuSurfaceTarget {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        if let Some(raw) = &self.raw {
            return raw.window_handle();
        }
        self.window.window_handle()
    }
}

impl raw_window_handle::HasDisplayHandle for CpuSurfaceTarget {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        if let Some(raw) = &self.raw {
            return raw.display_handle();
        }
        self.window.display_handle()
    }
}

/// CPU renderer wrapping softbuffer
pub struct CpuRenderer {
    _context: softbuffer::Context<CpuSurfaceTarget>,
    surface: softbuffer::Surface<CpuSurfaceTarget, CpuSurfaceTarget>,
    width: u32,
    height: u32,
    // Deliberately skips DwmFlush on the first present while the window is
    // still hidden, saving ~8-16ms of time-to-first-frame.
    first_present: bool,
    /// Counter of initial full-present frames after a surface resize to ensure the newly
    /// allocated DIB is completely presented to the window DC without damage racing.
    /// Also gates full repaint: a freshly reallocated DIB is uninitialized memory
    /// (CreateDIBSection does not zero), so these frames must repaint every pixel.
    just_resized: u32,
    /// Pending engine-frame capture request (inspector diagnostics). The next
    /// rendered frame is snapshotted to this PNG path before presentation.
    frame_capture: Option<std::path::PathBuf>,
}

#[cfg(target_os = "windows")]
#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmFlush() -> i32;
}

#[cfg(target_os = "windows")]
#[link(name = "gdi32")]
unsafe extern "system" {
    fn GdiFlush() -> i32;
}

#[cfg(target_os = "windows")]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryPerformanceCounter(value: *mut i64) -> i32;
    fn QueryPerformanceFrequency(value: *mut i64) -> i32;
}

/// One CPU present's deadline relative to DWM's reported vblank clock.
///
/// This is diagnostic-only: it proves whether a completed GDI present crossed
/// the next vblank instead of assuming a nominal monitor refresh rate.
#[derive(Clone, Copy, Debug)]
pub struct VblankDeadline {
    release_qpc: u64,
    next_vblank_qpc: u64,
    qpc_frequency: u64,
    pub wait_us: u64,
    pub refresh_us: u64,
    pub budget_us: u64,
}

/// Completed timing sample for one CPU present.
#[derive(Clone, Copy, Debug)]
pub struct CpuPresentVblankSample {
    pub wait_us: u64,
    pub refresh_us: u64,
    pub budget_us: u64,
    pub submit_us: u64,
    pub missed_vblank: bool,
}

#[cfg(target_os = "windows")]
fn qpc_now() -> Option<u64> {
    // SAFETY: `value` is a live, aligned, initialized `i64`;
    // QueryPerformanceCounter writes exactly one `i64` through the pointer
    // per its Win32 contract.
    unsafe {
        let mut value = 0i64;
        (QueryPerformanceCounter(&mut value) != 0 && value >= 0).then_some(value as u64)
    }
}

#[cfg(target_os = "windows")]
fn qpc_frequency() -> Option<u64> {
    // SAFETY: `value` is a live, aligned, initialized `i64`;
    // QueryPerformanceFrequency writes exactly one `i64` through the pointer
    // per its Win32 contract.
    unsafe {
        let mut value = 0i64;
        (QueryPerformanceFrequency(&mut value) != 0 && value > 0).then_some(value as u64)
    }
}

// Pure vblank math: exercised by the unit tests on every target, and by the
// DWM path on Windows. Gating to `windows | test` keeps the math testable
// everywhere without leaving an unused item in non-Windows release builds.
#[cfg(any(target_os = "windows", test))]
fn next_vblank_after(now_qpc: u64, vblank_qpc: u64, refresh_period_qpc: u64) -> Option<u64> {
    let elapsed = now_qpc.checked_sub(vblank_qpc)?;
    let periods = elapsed.checked_div(refresh_period_qpc)?;
    vblank_qpc.checked_add(periods.checked_add(1)?.checked_mul(refresh_period_qpc)?)
}

#[cfg(target_os = "windows")]
fn dwm_next_vblank_after(now_qpc: u64) -> Option<(u64, u64)> {
    use windows_sys::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};

    // SAFETY: `timing` is a zero-initialized `DWM_TIMING_INFO` whose `cbSize`
    // is set to `size_of::<DWM_TIMING_INFO>()` below, before the FFI call, as
    // the DwmGetCompositionTimingInfo contract requires; the null HWND
    // argument is documented-valid on Windows 8.1+, and `&mut timing` is a
    // valid pointer for the call's duration.
    unsafe {
        let mut timing: DWM_TIMING_INFO = std::mem::zeroed();
        std::ptr::addr_of_mut!(timing.cbSize)
            .write_unaligned(std::mem::size_of::<DWM_TIMING_INFO>() as u32);
        // Windows 8.1+ requires a null HWND here; timing is compositor-global.
        if DwmGetCompositionTimingInfo(std::ptr::null_mut(), &mut timing) != 0 {
            return None;
        }
        let vblank_qpc = std::ptr::addr_of!(timing.qpcVBlank).read_unaligned();
        let refresh_period_qpc = std::ptr::addr_of!(timing.qpcRefreshPeriod).read_unaligned();
        Some((
            next_vblank_after(now_qpc, vblank_qpc, refresh_period_qpc)?,
            refresh_period_qpc,
        ))
    }
}

// QPC and DWM composition timing are Windows-compositor concepts with no
// portable equivalent, so the non-Windows arms report "no vblank deadline
// available" through the same `None` channel the Windows path already uses
// when a QPC/DWM call fails. Callers propagate `None` and simply present
// without deadline instrumentation; nothing is fabricated.
#[cfg(not(target_os = "windows"))]
fn qpc_now() -> Option<u64> {
    None
}

#[cfg(not(target_os = "windows"))]
fn qpc_frequency() -> Option<u64> {
    None
}

#[cfg(not(target_os = "windows"))]
fn dwm_next_vblank_after(_now_qpc: u64) -> Option<(u64, u64)> {
    None
}

/// Wait using the existing DWM path, then capture the next composition vblank
/// deadline for instrumentation around the following GDI submit.
pub fn wait_for_vblank_with_deadline() -> Option<VblankDeadline> {
    let started = qpc_now()?;
    wait_for_vblank();
    let released = qpc_now()?;
    let qpc_frequency = qpc_frequency()?;
    let (next_vblank_qpc, refresh_period_qpc) = dwm_next_vblank_after(released)?;
    Some(VblankDeadline {
        release_qpc: released,
        next_vblank_qpc,
        qpc_frequency,
        wait_us: released.saturating_sub(started).saturating_mul(1_000_000) / qpc_frequency,
        refresh_us: refresh_period_qpc.saturating_mul(1_000_000) / qpc_frequency,
        budget_us: next_vblank_qpc
            .saturating_sub(released)
            .saturating_mul(1_000_000)
            / qpc_frequency,
    })
}

/// Finish a vblank diagnostic after `buffer.present()` and `GdiFlush()`.
pub fn finish_vblank_deadline(deadline: VblankDeadline) -> Option<CpuPresentVblankSample> {
    let completed = qpc_now()?;
    Some(CpuPresentVblankSample {
        wait_us: deadline.wait_us,
        refresh_us: deadline.refresh_us,
        budget_us: deadline.budget_us,
        submit_us: completed
            .saturating_sub(deadline.release_qpc)
            .saturating_mul(1_000_000)
            / deadline.qpc_frequency,
        missed_vblank: completed >= deadline.next_vblank_qpc,
    })
}

/// Force the GDI batch out of the current thread's queue so DWM can composite
/// a softbuffer BitBlt that happened outside the event loop (pre-loop presents
/// are never captured until the GDI batch is flushed).
pub fn flush_gdi_batch() {
    #[cfg(target_os = "windows")]
    // SAFETY: `GdiFlush` takes no parameters; it only flushes the calling
    // thread's GDI batch, so the FFI contract has no pointer preconditions.
    unsafe {
        let _ = GdiFlush();
    }
}

/// Wait for display VBlank via platform-specific VSync (e.g. DwmFlush on Windows).
///
/// Calls Win32 `DwmFlush()` on Windows right before softbuffer presentation to align thread
/// execution with the DWM composition VBlank boundary. On non-Windows platforms, this is a no-op.
pub fn wait_for_vblank() {
    #[cfg(target_os = "windows")]
    // SAFETY: `DwmFlush` takes no parameters; it blocks the calling thread
    // until the next DWM composition refresh, with no pointer preconditions.
    unsafe {
        let _ = DwmFlush();
    }
}

impl CpuRenderer {
    /// Create a new CPU renderer for the given window (main-thread callers;
    /// handles are derived from the live winit window).
    pub fn new(window: Arc<Window>) -> Result<Self, softbuffer::SoftBufferError> {
        Self::with_target(CpuSurfaceTarget::from_window(window))
    }

    /// Create a CPU renderer from an explicit surface target. Frame-thread
    /// bring-up supplies pre-captured raw handles here, because winit refuses
    /// to hand out window handles off the event-loop thread.
    pub fn with_target(target: CpuSurfaceTarget) -> Result<Self, softbuffer::SoftBufferError> {
        let context = softbuffer::Context::new(target.clone())?;
        let mut surface = softbuffer::Surface::new(&context, target.clone())?;

        let size = target.window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);
        let width_nz = NonZeroU32::new(width).expect("width is clamped above zero");
        let height_nz = NonZeroU32::new(height).expect("height is clamped above zero");
        // softbuffer win32 panics on buffer_mut() if resize was never called.
        // Configure the surface immediately so the first frame (and any
        // GPU→CPU fallback instance) can present without waiting for a resize event.
        let _ = surface.resize(width_nz, height_nz);

        Ok(Self {
            _context: context,
            surface,
            width,
            height,
            first_present: true,
            // The initial surface.resize above allocated an uninitialized DIB;
            // the first frames must be full repaints like any post-resize frame.
            just_resized: 2,
            frame_capture: None,
        })
    }

    /// Set the pending engine-frame capture target. The NEXT rendered frame is
    /// snapshotted to this PNG path right before presentation. Cold-path
    /// inspector diagnostics only.
    pub fn set_frame_capture(&mut self, path: std::path::PathBuf) {
        self.frame_capture = Some(path);
    }

    /// Begin a frame with explicit damaged rectangles for partial presentation.
    ///
    /// The draw_fn receives a mutable reference to the softbuffer buffer. When
    /// `damage_rects` is non-empty and not the first frame, `present_with_damage`
    /// is used so only damaged regions are blitted to the window DC, preserving
    /// untouched regions.
    pub fn render_frame_with_damage<F, R>(
        &mut self,
        damage_rects: &[nexa_render_core::DamageRect],
        draw_fn: F,
    ) -> Result<R, softbuffer::SoftBufferError>
    where
        F: FnOnce(&mut softbuffer::Buffer<'_, CpuSurfaceTarget, CpuSurfaceTarget>) -> R,
    {
        let is_first = self.first_present;
        let is_resize_grace = self.just_resized > 0;
        if self.just_resized > 0 {
            self.just_resized -= 1;
        }
        // Take the capture request and copy dimensions before the buffer
        // borrows self mutably (softbuffer Buffer keeps the surface borrow).
        let frame_capture = self.frame_capture.take();
        let (width, height) = (self.width, self.height);
        let mut buffer = self.buffer_mut()?;
        let result = draw_fn(&mut buffer);
        if let Some(path) = frame_capture {
            capture_softbuffer_frame(&buffer, width, height, &path);
        }

        let sb_damage: Vec<softbuffer::Rect> = damage_rects
            .iter()
            .filter_map(|r| clipped_present_damage(*r, width, height))
            .collect();

        if sb_damage.is_empty() || is_first || is_resize_grace {
            buffer.present()?;
        } else {
            buffer.present_with_damage(&sb_damage)?;
        }
        flush_gdi_batch();
        if is_first {
            self.first_present = false;
        }
        Ok(result)
    }

    /// Begin a frame, call the draw function with buffer access, then present
    ///
    /// This is the main entry point for full-frame CPU rendering.
    pub fn render_frame<F, R>(&mut self, draw_fn: F) -> Result<R, softbuffer::SoftBufferError>
    where
        F: FnOnce(&mut softbuffer::Buffer<'_, CpuSurfaceTarget, CpuSurfaceTarget>) -> R,
    {
        self.render_frame_with_damage(&[], draw_fn)
    }

    /// Get a mutable buffer for rendering (lower-level, prefer render_frame)
    fn buffer_mut(
        &mut self,
    ) -> Result<
        softbuffer::Buffer<'_, CpuSurfaceTarget, CpuSurfaceTarget>,
        softbuffer::SoftBufferError,
    > {
        self.surface.buffer_mut()
    }

    /// Resize the surface
    pub fn resize(&mut self, width: u32, height: u32) {
        let width = width.max(1);
        let height = height.max(1);
        let width = NonZeroU32::new(width).expect("width is clamped above zero");
        let height = NonZeroU32::new(height).expect("height is clamped above zero");

        if let Err(error) = self.surface.resize(width, height) {
            eprintln!("CPU renderer resize failed: {error}");
            return;
        }

        self.width = width.get();
        self.height = height.get();
        self.just_resized = 2;
    }

    /// Get current dimensions
    pub const fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// True while the softbuffer DIB may still be the freshly allocated,
    /// uninitialized bitmap from the most recent surface (re)allocation.
    /// Callers must repaint every pixel on such frames: damage-rect rendering
    /// assumes persistent buffer contents, which a reallocated DIB lacks.
    pub const fn needs_full_redraw(&self) -> bool {
        self.just_resized > 0
    }
}

/// Clip an axis-aligned bounding box to a surface area for softbuffer damage presentation.
pub fn clipped_present_damage(
    rect: nexa_render_core::DamageRect,
    surface_width: u32,
    surface_height: u32,
) -> Option<softbuffer::Rect> {
    let left = rect.x.max(0) as u32;
    let top = rect.y.max(0) as u32;
    let right = (i64::from(rect.x) + i64::from(rect.w)).clamp(0, i64::from(surface_width)) as u32;
    let bottom = (i64::from(rect.y) + i64::from(rect.h)).clamp(0, i64::from(surface_height)) as u32;
    let width = std::num::NonZeroU32::new(right.checked_sub(left)?)?;
    let height = std::num::NonZeroU32::new(bottom.checked_sub(top)?)?;

    Some(softbuffer::Rect {
        x: left,
        y: top,
        width,
        height,
    })
}

/// Snapshot the presented softbuffer words to a PNG. Cold-path diagnostics.
fn capture_softbuffer_frame(buffer: &[u32], width: u32, height: u32, path: &std::path::Path) {
    let mut rgba = Vec::with_capacity(buffer.len() * 4);
    for word in buffer {
        // Softbuffer words are 0xAARRGGBB on this platform layout.
        rgba.extend_from_slice(&[
            ((word >> 16) & 0xFF) as u8,
            ((word >> 8) & 0xFF) as u8,
            (word & 0xFF) as u8,
            ((word >> 24) & 0xFF) as u8,
        ]);
    }
    let save = image::RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| "engine capture dimensions mismatch".to_string())
        .and_then(|image| image.save(path).map_err(|error| error.to_string()));
    match save {
        Ok(()) => eprintln!("[inspect] engine-frame captured: {}", path.display()),
        Err(error) => eprintln!("[inspect] engine-frame capture failed: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{capture_softbuffer_frame, clipped_present_damage, next_vblank_after};

    #[test]
    fn next_vblank_uses_the_first_boundary_strictly_after_now() {
        assert_eq!(next_vblank_after(13, 0, 13), Some(26));
        assert_eq!(next_vblank_after(25, 0, 13), Some(26));
        assert_eq!(next_vblank_after(26, 0, 13), Some(39));
        assert_eq!(next_vblank_after(1, 2, 13), None);
    }

    #[test]
    fn present_damage_is_clipped_to_the_surface() {
        // Relocated verbatim with clipped_present_damage from engine dirty_rect.
        use nexa_render_core::DamageRect;
        let damage = clipped_present_damage(DamageRect::new(-10, 20, 30, 100), 100, 80).unwrap();
        assert_eq!((damage.x, damage.y), (0, 20));
        assert_eq!((damage.width.get(), damage.height.get()), (20, 60));
        assert!(clipped_present_damage(DamageRect::new(-30, 0, 20, 20), 100, 80).is_none());
    }

    #[test]
    fn captured_png_preserves_word_channel_layout() {
        // Byte-parity KAT for the moved capture writer: fixed softbuffer words
        // (0xAARRGGBB) must decode back with exactly R,G,B,A byte order and no
        // channel drift. Locks the raster output of the relocated code path.
        const W: u32 = 4;
        const H: u32 = 2;
        let words: Vec<u32> = vec![
            0xFF102030, 0x80406080, 0x01020304, 0xFFFFFFFF, 0x00000000, 0x7F7F7F7F, 0xA5A5A5A5,
            0xDEADBEEF,
        ];
        let dir = std::env::temp_dir().join("nexa_render_cpu_kat");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("capture_layout.png");

        capture_softbuffer_frame(&words, W, H, &path);

        let decoded = image::open(&path).expect("decode captured png").to_rgba8();
        assert_eq!((decoded.width(), decoded.height()), (W, H));
        for (i, px) in decoded.pixels().enumerate() {
            let word = words[i];
            let expect = [
                ((word >> 16) & 0xFF) as u8,
                ((word >> 8) & 0xFF) as u8,
                (word & 0xFF) as u8,
                ((word >> 24) & 0xFF) as u8,
            ];
            assert_eq!(px.0, expect, "channel drift at word {i} ({word:#010X})");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
