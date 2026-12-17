# VR Notification System — Performance Qualification

## Reference Environment

- **CPU:** Intel Core i7-8750H @ 2.20 GHz
- **RAM:** 31.8 GiB
- **OS:** Windows NT 10.0.26300.0 (x64 MSVC)
- **Toolchain:** `rustc 1.98.1` (`--release`: `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`)
- **Engine crates:** `nexa-render-core`, `nexa-render-cpu` (CPU offscreen backend; zero GPU device)

## Measured Offline / Headless Results (`cargo bench --bench render_benchmark`)

Every measured warm iteration uses a **distinct** `Notification` (unique `app_id`, `app_name`, `title`, `body`, and `created_at`) so `cosmic-text` shaping, `swash` glyph lookup, `nexa-render-cpu` rasterization, and RGBA8 rounded-card compositing run on 100% of samples.

| Metric | Target | Measured (Release) | Status |
| --- | --- | --- | --- |
| Render resolution & payload | `1024 × 256` RGBA8 (`1.00 MiB`) | `1,048,576` B (`1.00 MiB`) | Pass |
| Cold first render (font init + cache warm) | Informational | `25.901 ms` | Measured |
| Warm English distinct rasterization (median, n=200) | `≤ 2.0 ms` | `1.483 ms` | Pass |
| Warm English distinct rasterization (p99 / max) | `≤ 5.0 ms` | `2.416 ms` / `2.440 ms` | Pass |
| Warm Multilingual CJK+Emoji (median, n=200) | `≤ 2.0 ms` | `1.980 ms` | Pass |
| Warm Multilingual CJK+Emoji (p99 / max) | `≤ 5.0 ms` | `3.004 ms` / `3.322 ms` | Pass |
| Idle rendering operations | `0` | `0` (verified in integration tests) | Pass |
| Idle / fade texture uploads | `0` | `0` (verified in integration tests) | Pass |
| Private memory (`PrivateUsage`, 64× 128px icons + 300 renders) | `≤ 32 MiB` | `10.88 → 10.88 MiB` (`+0.00 MiB`) | Pass |
| Working set (`WorkingSetSize`, 64× 128px icons + 300 renders) | Informational | `16.13 → 16.18 MiB` | Measured |
| Gameplay ECS / Scene / GPU device overhead | None | None | Pass |

## Bounded Persistent Memory Breakdown (Default `1024 × 256`)

- `cpu_words`: `1.00 MiB` (`262,144 × 4 B`, preallocated once)
- `rgba_out`: `1.00 MiB` (`1,048,576 B`, preallocated once)
- `nexa-render-cpu::LinearBand`: `3.06 MiB` (retained once on first render)
- `IconCache` (cap 64, icons clamped to `≤ 128×128` BGRA8): `≤ 4.00 MiB`
- `SWASH_CACHE` (inside `nexa-render-cpu`): capped at `4,096` glyphs
- `NotificationQueue`: `≤ 16` pending, `≤ 64` dedup fingerprints, `≤ 128` burst-tracked apps

## Pending Live Hardware / OS-Session Measurements

The following Phase 5 / Phase 6 live-session metrics remain `UNVERIFIED` until run interactively with sparse MSIX registration, Windows notification consent, and an active SteamVR + HMD session:

1. **Daemon idle CPU %** (`GetProcessTimes` over ≥60 s idle with `WindowsNotificationListener` active and SteamVR connected/disconnected).
2. **Full live daemon memory** (`PrivateUsage` and `WorkingSetSize` including WinRT COM runtime + `openvr_api.dll`).
3. **SteamVR `SetOverlayRaw` / `SetOverlayAlpha` timings** and compositor frame-time impact under VR game load (Pico Neo 3 Pro).
4. **24-hour soak test** and HMD disconnect/reconnect verification.
