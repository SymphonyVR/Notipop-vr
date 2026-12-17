# VR Notification System — Architecture

## Overview

`vr-notifications` is a standalone, event-driven Rust desktop utility that captures operating-system notifications and renders them as a headset-relative VR overlay powered by **NexaEngine Embedded** (`nexa-render-core` + `nexa-render-cpu` + `nexa-font`) and **SteamVR OpenVR** (`openvr_sys`).

No gameplay ECS, Scene System, physics, audio, video, Tokio runtime, window event loop, or application-owned GPU device is initialized.

## Data Flow

```text
Windows WinRT UserNotificationListener (COINIT_MULTITHREADED)
  │  PlatformEvent (sync_channel, event-driven NotificationChanged)
  ▼
NotificationApp<P: VrPresenter> (static generic dispatch, zero dyn)
  ├─ NotificationFilter  (DND, pause, allowlist/blocklist, UTF-8 truncation, privacy)
  ├─ IconCache           (bounded LRU <= 64 decoded BGRA8 icons, synced with listener)
  ├─ NotificationQueue   (bounded FIFO pending <= 16, dedup ring <= 64, burst window <= 128 apps)
  ├─ EmbeddedNotificationRenderer
  │    ├─ nexa_render_core::RenderWorld      (persistent nodes & text runs updated in place)
  │    ├─ nexa_render_cpu::TexturePixelMirror (zero-copy Arc<Vec<u8>> icon mirror)
  │    ├─ nexa_render_cpu::PreparedText       (reused cosmic-text + swash glyph cache)
  │    └─ swizzle_rounded_rgba8               (branchless interior + corner-only SDF alpha)
  └─ ReactiveScheduler + VrPresenter
       ├─ SteamVrOverlay (VRApplication_Overlay, SetOverlayRaw RGBA8, SetOverlayAlpha fades)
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

- **Sparse MSIX Package Identity (`packaging/windows/`):**
  - `vr-notifications.exe.manifest` is embedded at link time via `build.rs` (`/MANIFEST:EMBED`).
  - `AppxManifest.xml` declares `uap10:AllowExternalContent`, `rescap:runFullTrust`, and `uap3:userNotificationListener`.
  - `register-sparse-package.ps1` packs, signs, and registers the sparse package pointing to `target/<profile>` via `Add-AppxPackage -ExternalLocation`.
- **SteamVR Overlay (`packaging/steamvr/vr-notifications.vrmanifest`):**
  - Connects via `EVRApplicationType_VRApplication_Overlay` (`openvr_sys`).
  - Submits 1 MiB RGBA8 (`1024×256×4`) buffers via `IVROverlay::SetOverlayRaw` and configures `VROverlayFlags_IsPremultiplied` to match `OverlayConfig.premultiplied_alpha`.
  - Polls bounded runtime lifecycle events (`VREvent_Quit`) during scheduled health checks and automatically reconnects and re-submits active notifications after SteamVR restarts.
