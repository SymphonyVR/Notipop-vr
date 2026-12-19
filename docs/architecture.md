# Notipop-VR — Architecture

## Overview

**Notipop-VR** (`notipop-vr`) is a standalone, event-driven Rust desktop utility that captures operating-system notifications and renders them as a headset-relative VR overlay powered by **NexaEngine Embedded** (`nexa-render-core` + `nexa-render-cpu` + `nexa-font`) and **SteamVR OpenVR** (`openvr_sys`).

No gameplay ECS, Scene System, physics, audio, video, Tokio runtime, window event loop, or application-owned GPU device is initialized.

## Data Flow

```text
Windows Notification Listener (static concrete enum: WinRt | WpnDb, zero dyn)
  ├─ Path A (Package Identity / Dev Mode): WinRT UserNotificationListener (COINIT_MULTITHREADED)
  │    ├─ Tier 1: read-only wpndatabase.db toast XML (custom PFP / hero / inline image)
  │    └─ Tier 2: WinRT AppDisplayInfo::GetLogo (cached per app_id)
  └─ Path B (Zero-Dev-Mode Portable Fallback): Overlapped ReadDirectoryChangesW + winsqlite3.dll
       ├─ Event-driven kernel wait on %LOCALAPPDATA%\Microsoft\Windows\Notifications\ (0% idle CPU)
       ├─ Tier 1: local <image> directly from wpndatabase.db toast Payload XML
       └─ Tier 2: shell:AppsFolder (IShellItem + IShellItemImageFactory) display name & 192×192 RGBA8 icon
  ▼ PlatformEvent (sync_channel)
NotificationApp<P: VrPresenter> (static generic dispatch, zero dyn)
  ├─ NotificationFilter  (DND, pause, allowlist/blocklist, UTF-8 truncation, privacy)
  ├─ IconCache           (bounded LRU <= 64 decoded BGRA8 icons, concentric rounded/circle corners)
  ├─ NotificationQueue   (bounded FIFO pending <= 16, dedup ring <= 64, burst window <= 128 apps)
  ├─ EmbeddedNotificationRenderer
  │    ├─ nexa_render_core::RenderWorld      (persistent nodes & text runs updated in place)
  │    ├─ nexa_render_cpu::TexturePixelMirror (zero-copy Arc<Vec<u8>> icon mirror)
  │    ├─ nexa_render_cpu::PreparedText       (reused cosmic-text + swash glyph cache)
  │    ├─ apply_cas_sharpen                   (AVX2 fearless_simd 5-tap Q5 edge-clamped CAS)
  │    └─ swizzle_rounded_rgba8               (branchless interior + corner-only SDF alpha)
  ├─ DashboardState + Lazy DashboardRenderer  (allocated ONLY while Settings tab is focused;
  │                                            DamageRect dirty-rect partial redraw; 0 B when closed)
  └─ ReactiveScheduler + VrPresenter
       ├─ SteamVrOverlay (VRApplication_Overlay, SetOverlayRaw RGBA8, SetOverlayAlpha fades,
       │                  HMD PPD auto-matching, CreateDashboardOverlay taskbar tab)
       └─ HeadlessPresenter (tests, dry-run, benchmarks)
```

## Compile-Time Contracts (AOT / Rule 10)

- **Static specialization:** `NotificationApp<P: VrPresenter>` monomorphizes directly over `SteamVrOverlay` (production) or `HeadlessPresenter` (`--dry-run` / tests). There is zero `dyn` dispatch, `TypeId`/`Any` lookup, or dynamic plugin loading in the render or presentation path.
- **Render-on-demand:** `EmbeddedNotificationRenderer::render_notification` executes only when the active notification changes (new activation, in-place OS update, promotion, or SteamVR reconnect). Idle periods, static visible display, and opacity fade-in/fade-out perform **0 renders and 0 texture uploads** (fades update only OpenVR `SetOverlayAlpha`).
- **Privacy by construction:**
  - `Notification::fmt::Debug` redacts `title` and `body` to byte counts so logs cannot leak message contents.
  - No notification history is persisted to disk; no network dependencies exist.
  - Hiding or expiring a VR notification never dismisses the original Windows notification.

## Windows Packaging & SteamVR Integration

- **Dual-Backend Windows Notification Capture (`src/platform/windows.rs`, `src/platform/wpn_listener.rs`):**
  - Default `listener_backend: Auto` (configurable in `notipop-vr.ron`, via `--listener-backend`, or live in the SteamVR Dashboard **Appearance & Behavior** tab) checks whether Windows Package Identity is already active or **Developer Mode** is enabled (`HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock\AllowDevelopmentWithoutDevLicense`):
    - **When available:** stages the embedded `AppxManifest.xml` in `%LOCALAPPDATA%\vr-notifications\identity\`, registers via `PackageManager::RegisterPackageByUriAsync`, relaunches once, and runs the official WinRT `UserNotificationListener` (`--unregister-identity` removes it cleanly).
    - **When Developer Mode is disabled (or registration/access is unavailable):** skips AppX registration/relaunch completely and starts the portable `wpndatabase.db` watcher (`ReadDirectoryChangesW` + `System32\winsqlite3.dll` + `shell:AppsFolder` `IShellItemImageFactory`), requiring zero Developer Mode, zero MSIX, and zero admin privileges.
    - **Live supervision & UI sync:** `WindowsNotificationListener` runs a bounded 5 s availability monitor (0% idle CPU) + `ListenerCommand` channel so switching modes in Settings takes effect immediately, and runtime Developer Mode or WinRT Notification Access revocation automatically falls back to `WpnDB` and emits `PlatformEvent::BackendStatusChanged` (immediately graying out unavailable buttons and showing `Fallback` status in Settings).
  - A Windows single-instance named mutex (`Local\NexaVR.Notifications.Daemon.SingleInstance`) prevents duplicate daemon instances from colliding on the SteamVR overlay key.
- **SteamVR Overlay & Dashboard Settings (`src/vr/steamvr.rs` & `src/ui/dashboard.rs`):**
  - Connects via `EVRApplicationType_VRApplication_Overlay` (`openvr_sys`) with zero application-owned GPU device.
  - Sizes the notification card (`3.2:1` accessible layout, `1024×320` manual baseline) to `1.20×` the connected HMD's angular pixel density (`~640×200` / `0.49 MiB` at default `0.85 m` placement on Pico Neo 3 Pro; `648×204` / `0.50 MiB` in the `render_benchmark` reference profile), submits RGBA8 buffers via `IVROverlay::SetOverlayRaw`, sets `ColorSpace_Gamma`, configures `VROverlayFlags_IsPremultiplied`, and drives `120 ms` / `240 ms` fades solely through `SetOverlayAlpha`.
  - Registers a Standable-style SteamVR taskbar tab (`CreateDashboardOverlay`, `1024×720`) with a live 3D Preview Card, `Face Eyes` automatic HMD orientation, explicit `Apply` / `Save` / `Revert` / `Defaults` controls, and lazy `DashboardRenderer` teardown (`0 B` renderer buffers when inactive).
  - Auto-registers a standalone `.vrmanifest` under `%LOCALAPPDATA%\vr-notifications\steamvr\vr-notifications.vrmanifest` pointing to `current_exe()`, syncs with SteamVR's Startup Overlay Apps toggle, and automatically recovers after SteamVR restarts.
