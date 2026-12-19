# VR Notification System — Performance Qualification

## Reference Environment

- **CPU:** Intel Core i7-8750H @ 2.20 GHz (AVX2)
- **GPU (external comparison probe only):** NVIDIA GeForce RTX 2060
- **RAM:** 31.8 GiB
- **OS:** Windows 11 (NT 10.0.26300.0, x64 MSVC)
- **Toolchain:** `rustc 1.98.1` (`--release`: `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`)
- **Engine crates:** `nexa-render-core`, `nexa-render-cpu`, `nexa-font` (CPU offscreen backend; **0 B** in-process VRAM)

## Measured Offline / Headless Results (`cargo bench --bench render_benchmark`)

Every measured warm notification iteration uses a **distinct** `Notification` (unique `app_id`, `app_name`, `title`, `body`, and `created_at`) so `cosmic-text` shaping, `swash` glyph lookup, `nexa-render-cpu` rasterization, AVX2 CAS sharpening, and rounded-card RGBA8 swizzling run on 100% of samples.
The `648×204` (`0.50 MiB`) profile is the `render_benchmark` HMD-matched reference size; default `0.85 m` placement on Pico Neo 3 Pro (`2560` eye width, `~98°` FOV) computes `~640×200` (`0.49 MiB`).

| Metric | Target | Measured (Release) | Status |
| --- | --- | --- | --- |
| HMD-matched benchmark payload (`648×204` RGBA8) | `≤ 1.00 MiB` | `528,768 B` (`0.50 MiB`) | Pass |
| Full baseline payload (`1024×320` RGBA8, `3.2:1` accessible layout) | Informational | `1,310,720 B` (`1.25 MiB`) | Measured |
| Warm English distinct rasterization (`648×204`, `CAS=0.35`, median) | `≤ 2.0 ms` | `1.405 ms` | Pass |
| Warm English distinct rasterization (`648×204`, `CAS=0.35`, p99) | `≤ 5.0 ms` | `2.831 ms` | Pass |
| Warm Multilingual CJK+Emoji (`648×204`, `CAS=0.35`, median / p99) | `≤ 2.0 ms` / `≤ 5.0 ms` | `1.626 ms` / `2.955 ms` | Pass |
| Isolated AVX2 CAS (`648×204`, `strength=0.35`, `0` allocs) | Fast, zero-alloc | `155.7 µs` (`6.48×` vs scalar) | Pass |
| Isolated AVX2 CAS (`1024×320`, `strength=0.35`, `0` allocs) | Fast, zero-alloc | `391.8 µs` (`7.03×` vs scalar) | Pass |
| Steady-state repeated render allocations (`n = 50`) | `0` allocs | `0` allocs (`0 B`) | Pass |
| Idle rendering operations & texture uploads | `0` / `0` | `0` / `0` (verified in integration tests) | Pass |
| Fade-in (`120 ms`) / fade-out (`240 ms`) texture uploads | `0` | `0` (`SetOverlayAlpha` only) | Pass |
| Private RAM (`PrivateUsage`, `64× 128×128` icons + `600` burst renders) | `≤ 32 MiB`, no growth | `15.89 MiB` (`+0.00 MiB` across 600 bursts) | Pass |
| Private RAM — idle vs. SteamVR Dashboard open (`1024×720`) | `≤ 32 MiB` | `15.94 MiB` idle / `24.75 MiB` dashboard active (`PeakCommit = 24.95 MiB`) | Pass |
| Gameplay ECS / Scene / GPU device overhead | None | None (`0 B` in-process VRAM) | Pass |

## Why CPU Rendering (`SetOverlayRaw`) Is the Default

A separate external non-production GPU overhead probe (measured on RTX 2060 for a `1024×720` RGBA8 texture) evaluated bare graphics device creation cost before any application logic:

- **Bare D3D11 (`DEFAULT` + `STAGING`):** `665.23 ms` init, `+53.25 MiB` device-only (`+46.58 MiB` RAM + `+6.66 MiB` VRAM), `+62.19 MiB` active (`+21.08 MiB` RAM retained after drop).
- **Bare Vulkan (`vulkan-1.dll`):** `1,204.72 ms` init, `+182.59 MiB` device-only (`+172.29 MiB` RAM + `+10.30 MiB` VRAM), `+191.84 MiB` active (`+129.31 MiB` RAM + `+1.00 MiB` VRAM retained after drop).

Both exceed the `< 40 MiB` combined RAM + VRAM overhead ceiling on their own, validating **NexaEngine Embedded CPU** (`15.94 MiB` idle, `0 B` VRAM) as the default backend for a background VR utility.

## Bounded Persistent Memory Breakdown

- **Notification renderer (`648×204` HMD-matched / `1024×320` manual):**
  - `cpu_words`: `0.50 MiB` / `1.25 MiB` (preallocated once)
  - `rgba_out`: `0.50 MiB` / `1.25 MiB` (preallocated once)
  - `cas_rows`: `~8 KiB` / `~12 KiB` L1-resident 3-row rolling scratch buffer (padded `+64 B` stride)
- **`DashboardRenderer` (`1024×720`):** `~8.7 MiB` active ONLY while the SteamVR Settings tab is focused; dropped immediately (`None`) when leaving the tab (`0 B` during gameplay).
- **`IconCache` (cap `64`, icons clamped to `≤ 192×192` BGRA8):** `≤ 9.00 MiB` worst-case; all `AppIcon` constructors (`decode_encoded*` and `from_rgba8`) apply concentric rounded-rect or circular alpha masking once at creation time so `TexturePixelMirror` always adopts `icon.bgra` zero-copy via `Arc::clone`.
- **`SWASH_CACHE` (inside `nexa-render-cpu`):** capped at `4,096` glyphs.
- **`NotificationQueue`:** `≤ 16` pending, `≤ 64` dedup fingerprints, `≤ 128` burst-tracked apps.

## Pending / Unverified Live-Session Measurements

While live Windows `UserNotificationListener` delivery, custom toast images (`wpndatabase.db`), SteamVR overlay presentation, HMD PPD matching, Dashboard Settings interaction, and `Ctrl+C` shutdown have been exercised functionally on Windows 11 + SteamVR + Pico Neo 3 Pro, the following formal live-session telemetry metrics remain `UNVERIFIED` in automated logs:

1. **Daemon idle CPU %** (`GetProcessTimes` over ≥60 s idle with `WindowsNotificationListener` active and SteamVR connected/disconnected).
2. **Full live daemon memory** (`PrivateUsage` and `WorkingSetSize` including WinRT COM runtime + `openvr_api.dll`).
3. **SteamVR `SetOverlayRaw` / `SetOverlayAlpha` compositor frame-time impact** under sustained VR game load.
4. **24-hour continuous soak test** (all in-process caches and queues are strictly bounded with `+0.00 MiB` growth across `600`-burst offline stress tests).
