<div align="center">

<img src="docs/assets/gui-cards/steamvr-taskbar-icon.png" alt="Notipop-VR Icon" width="88" />

# Notipop-VR

**Lightweight, zero-idle Windows notifications in SteamVR — powered by NexaEngine Embedded**

[![Download Latest Release](https://img.shields.io/github/v/release/SymphonyVR/Notipop-vr?label=Download%20for%20Windows&logo=windows&style=for-the-badge&color=2563eb)](https://github.com/SymphonyVR/Notipop-vr/releases/download/v0.4.1/notipop-vr-v0.4.1-win64.zip)
[![Platform](https://img.shields.io/badge/Windows%2010%2F11%20x64-SteamVR-0ea5e9?style=for-the-badge)](https://github.com/SymphonyVR/Notipop-vr/releases/latest)
[![License](https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-22c55e?style=for-the-badge)](LICENSE-MIT)

### 👉 [Download `notipop-vr-v0.4.1-win64.zip` (Direct Download)](https://github.com/SymphonyVR/Notipop-vr/releases/download/v0.4.1/notipop-vr-v0.4.1-win64.zip)

*Portable unzip-and-run build — no Developer Mode, no admin rights, no installer required.*  
*[Release notes, VirusTotal scans & SHA-256 checksums →](https://github.com/SymphonyVR/Notipop-vr/releases/latest)*

</div>

---

## Trailer

https://github.com/user-attachments/assets/bb0a4c44-3ecd-4028-9ed9-fe5613d7ce5e

---

## Download & Run (Windows)

1. Click [**Download `notipop-vr-v0.4.1-win64.zip`**](https://github.com/SymphonyVR/Notipop-vr/releases/download/v0.4.1/notipop-vr-v0.4.1-win64.zip) (or browse [all releases](https://github.com/SymphonyVR/Notipop-vr/releases/latest)).
2. Extract the zip to any folder (for example, `C:\Tools\Notipop-VR\`).
3. Double-click **`notipop-vr.exe`**.
   - Notipop-VR connects to **SteamVR** automatically (and registers SteamVR auto-start by default).
   - Click the **Notipop-VR** icon on the SteamVR Dashboard taskbar to tune placement, animations, appearance, privacy, and auto-updates in real time.

> **Windows SmartScreen / Antivirus Note:** Notipop-VR is a free, open-source, currently unsigned Windows binary while Authenticode code signing is being set up. Every official release includes `SHA256SUMS.txt` plus offline Ed25519 + NIST FIPS 205 (`SLH-DSA-SHA2-128s`) signatures and a VirusTotal scan link on the release page.

---

## Preview

<div align="center">
  <img src="docs/assets/gui-cards/notification-discord.png" alt="Discord notification overlay card in VR" width="520" />
</div>

<br />

| Placement & Live 3D Preview | Animation & Queue Timing | Built-in Signed Auto-Updates |
| :---: | :---: | :---: |
| <img src="docs/assets/gui-cards/dashboard-placement-saved.png" alt="Placement tab" width="280" /> | <img src="docs/assets/gui-cards/dashboard-animation-default.png" alt="Animation tab" width="280" /> | <img src="docs/assets/gui-cards/dashboard-updates-default.png" alt="Updates tab" width="280" /> |

---

## Overview

A lightweight, standalone, event-driven VR notification forwarder that renders operating-system notifications into SteamVR overlays using **NexaEngine Embedded** (`nexa-render-core` + `nexa-render-cpu`) — with **zero** gameplay ECS, Scene System, window loop, or dedicated GPU device.

Notifications appear smoothly in your field of view, stay readable without distracting from your VR game, fade/pop smoothly via SteamVR compositor alpha and scale, and disappear automatically without dismissing the original Windows notification.

---

## Key Features

- **Zero-Developer-Mode portable Windows support (`Auto` dual-backend):**
  - If Windows Package Identity or **Developer Mode** is available, Notipop-VR automatically uses Microsoft's official WinRT `UserNotificationListener` API (auto-registering sparse Package Identity with zero certificates or UAC prompt).
  - If Developer Mode is **disabled** (standard Windows PCs), Notipop-VR automatically switches to its **portable `wpndatabase.db` watcher** (`ReadDirectoryChangesW` + `System32\winsqlite3.dll` + `shell:AppsFolder` icons) — unzip and run with **zero Developer Mode, zero MSIX, zero certificates, and zero admin rights**.
- **Event-driven, zero-idle overhead:** Uses OS event callbacks (WinRT `NotificationChanged` or overlapped `ReadDirectoryChangesW` kernel waits) instead of polling. Performs **0 renders** and **0 texture uploads** while idle or displaying a static card; SteamVR handles head-tracking and fade opacity (`SetOverlayAlpha`).
- **CPU-only NexaEngine Embedded rendering:** Rasterizes offscreen rounded-card RGBA8 overlays without creating a DX11/Vulkan/WGPU device, keeping in-process VRAM at **0 B** and private RAM around **15.9 MiB** idle (`24.75 MiB` while the SteamVR Dashboard settings tab is open, `24.95 MiB` peak commit).
- **VR-accessible typography & optics:**
  - `3.2:1` card layout (`0.43 m` wide at `[0.0, -0.28, -0.85]`, `-18°` resting-gaze pitch, `0.15` curvature) with `~1.45°` title and `~1.13°` body angular height (above the `≥1.0°` comfortable VR legibility threshold) and WCAG AAA (`>13:1`) dark-slate contrast.
  - **HMD PPD auto-matching:** Queries `IVRSystem` once on connect to size the offscreen buffer to `1.20×` the headset's angular pixel density (e.g., `~640×200` / `0.49 MiB` at default placement on Pico Neo 3 Pro, or `648×204` / `0.50 MiB` in the `render_benchmark` HMD-matched reference profile), avoiding heavy un-mipmapped bilinear blur while halving upload bandwidth.
  - **AVX2 `fearless_simd` CPU CAS sharpening:** Zero-allocation, branchless, edge-clamped 5-tap Q5 sharpening (`155.7 µs` at `648×204`, `6.48×` faster than scalar) with strict `[min, max]` neighbor clamping for zero ringing halos.
- **Per-notification custom images & crisp rounded frames:** Two-tier icon pipeline reads per-notification custom images (e.g., Discord sender avatars / PFPs, hero/inline images) from Windows' local `wpndatabase.db` read-only via `System32\winsqlite3.dll`, falling back to cached WinRT app logos, and applies smooth anti-aliased concentric rounded corners (or circular crops when `hint-crop="circle"` is set) so full-bleed square images fit cleanly inside the rounded icon frame.
- **Standable-style SteamVR Dashboard Settings tab:** Click the **Notipop-VR** icon on the SteamVR taskbar to adjust position (`X`/`Y`/distance), `Pitch`/`Yaw`, `Face Eyes` auto-orientation, physical width, text scale, opacity, curvature, CAS sharpness, entry/exit/queued animations (`Fade` / `Pop`), animation timing, display duration, anchor presets (`Top`, `Center`, `Bottom`, `Bottom-Left`, `Bottom-Right`), `Auto PPD`, `DND`, `Privacy`, `Autostart`, **Updates**, and live **Listener Backend** (`Auto` / `WinRT` / `WpnDB`) against a live 3D Preview Card — with explicit `Apply` / `Save` / `Revert` / `Defaults` controls and lazy renderer teardown (`0 B` dashboard buffers when closed).
- **Cryptographically verified GitHub auto-updater:** Checks GitHub Releases automatically (toggleable in the **Updates** tab; supports immediate same-startup or next-startup install) and verifies every release with **SHA-256 + Ed25519 + post-quantum NIST FIPS 205 (`SLH-DSA-SHA2-128s`)** signatures and strict anti-downgrade / zip-safety checks before updating in place.
- **Single-instance daemon guard & clean unregistration:** Prevents duplicate daemon collisions via a Windows named mutex, and cleanly removes optional sparse Package Identity with `--unregister-identity`.
- **Bounded, privacy-first notification core:**
  - Per-application allowlists/blocklists, deduplication, burst protection, bounded queue (`16` pending), bounded LRU icon cache (`64` icons), Do-Not-Disturb, and privacy masking (`Off`, `HideBody`, `HideTitleAndBody`).
  - Notification titles and bodies are kept strictly local, redacted from debug output/diagnostics, never persisted to disk, and never dismissed from Windows Action Center when hidden in VR.
- **Resilient SteamVR integration:** Automatically recovers the overlay after SteamVR restarts or HMD disconnects, with optional SteamVR auto-launch registration.

---

## Building from Source

### Prerequisites

- **OS:** Windows 10/11 (x64) — works out of the box with **no Developer Mode required** (automatically uses WinRT `UserNotificationListener` when Developer Mode / Package Identity is available, and falls back to the portable `wpndatabase.db` watcher otherwise).
- **VR Runtime:** SteamVR (OpenVR).
- **Toolchain (building from source only):** Rust `1.98.1` (edition `2024`), MSVC C++ build tools, and CMake (for `openvr_sys`).
- **Engine dependency (vendored temporarily):** Minimal **NexaEngine Embedded** crates (`nexa-render-core`, `nexa-render-cpu`, `nexa-font`, plus the OFL-1.1 `NotoSansJP-VariableFont_wght.ttf` font) are vendored under [vendor/nexa-engine/](vendor/nexa-engine/README.md) so this repository builds completely standalone until NexaEngine is published publicly.

### Build & Run Commands

```powershell
# Build release binary
cargo build --release

# 1. Verify active Windows listener backend (WinRT if Dev Mode is on, portable wpndb otherwise)
.\target\release\notipop-vr.exe --probe-windows

# 2. Verify SteamVR overlay submission while SteamVR is running
.\target\release\notipop-vr.exe --probe-steamvr

# 3. Run Notipop-VR
.\target\release\notipop-vr.exe
```

Optional preview / backend testing without a headset:

```powershell
# Render a sample notification card to a transparent PNG
.\target\release\notipop-vr.exe --render-preview preview.png

# Force-test the zero-Developer-Mode portable wpndatabase.db watcher directly
.\target\release\notipop-vr.exe --probe-windows --listener-backend wpndb

# Run the live Windows listener with a headless presenter (no SteamVR required)
.\target\release\notipop-vr.exe --dry-run
```

---

## CLI Options

| Option | Description |
| --- | --- |
| `--config <PATH>` | Load/save RON configuration file (default: `<exe_dir>/notipop-vr.ron`, falls back to legacy `vr-notifications.ron`) |
| `--write-default-config <PATH>` | Write default RON configuration to `<PATH>` and exit |
| `--listener-backend <MODE>` | Select Windows listener: `auto` (default: WinRT if Dev Mode/identity available, else `wpndb`), `winrt`, or `wpndb` |
| `--render-preview <OUT.png>` | Render a sample notification card via NexaEngine CPU to PNG |
| `--render-dashboard-preview <OUT.png>` | Render the SteamVR Dashboard settings panel preview to PNG |
| `--probe-windows` | Verify active Windows listener backend, notification access, and sanitized icon diagnostics |
| `--probe-steamvr` | Connect to SteamVR and display a sample rendered overlay card |
| `--dry-run` | Run live Windows listener against a headless presenter (no SteamVR) |
| `--register-steamvr-autostart` | Generate `%LOCALAPPDATA%\vr-notifications\steamvr\vr-notifications.vrmanifest` for the running executable and enable SteamVR auto-launch |
| `--unregister-steamvr-autostart` | Disable SteamVR auto-launch |
| `--unregister-identity` | Remove the optional auto-registered Windows sparse Package Identity |
| `-V`, `--version` | Show version |
| `-h`, `--help` | Show CLI usage |

---

## Configuration (`notipop-vr.ron`)

Generate a starter configuration file with:

```powershell
.\target\release\notipop-vr.exe --write-default-config notipop-vr.ron
```

Key sections in `AppConfig` ([src/config.rs](src/config.rs)):

- **`overlay`:** `width_px` (`1024`), `height_px` (`320`), `physical_width_meters` (`0.43`), `position_meters` (`[0.0, -0.28, -0.85]`), `face_viewer` (`true`), `pitch_deg` (`-18.0`), `yaw_deg` (`0.0`), `curvature` (`0.15`), `opacity` (`0.96`), `corner_radius_px` (`26.0`), `premultiplied_alpha` (`true`), `auto_match_hmd_ppd` (`true`), `ppd_oversample` (`1.20`), `sharpen_strength` (`0.35`), `text_scale` (`1.0`), `entry_animation` (`Fade`), `exit_animation` (`Pop`), `queued_transition` (`Fade`), `fade_in_ms` (`120`), `fade_out_ms` (`240`).
- **`behavior`:** `display_duration_ms` (`5000`), `max_visible` (`1`), `max_pending` (`16`), `max_cached_icons` (`64`), `max_body_bytes` (`4096`), `max_title_bytes` (`256`), `dedup_window_ms` (`3000`), `burst_window_ms` (`10000`), `burst_max_per_app` (`5`), `do_not_disturb` (`false`), `privacy_mode` (`Off` | `HideBody` | `HideTitleAndBody`), `autostart_with_steamvr` (`true`), `listener_backend` (`Auto` | `WinRt` | `WpnDb`), `steamvr_health_check_ms` (`2000`).
- **`updates`:** `enabled` (`true`), `install_timing` (`SameStartup` | `NextStartup`).
- **`filter`:** Case-insensitive per-application allowlist and blocklist rules.

---

## Performance Summary

Measured offline on **Intel Core i7-8750H** (`31.8 GiB RAM`, Windows 11, release `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`) via `cargo bench --bench render_benchmark` (with architectural idle/upload invariants verified in `tests/integration.rs`):

| Metric | Target | Measured |
| --- | --- | --- |
| Idle rendering operations & texture uploads | `0` / `0` | **`0`** / **`0`** (verified in integration tests; daemon blocks on OS `recv_timeout`) |
| HMD-matched benchmark payload (`648×204` RGBA8) | `≤1.00 MiB` | **`0.50 MiB`** |
| Warm render — English (`648×204`, `CAS=0.35`, distinct text) | `≤2 ms` med / `≤5 ms` p99 | **`1.405 ms`** med / **`2.831 ms`** p99 |
| Warm render — Multilingual CJK+Emoji (`648×204`, `CAS=0.35`) | `≤2 ms` med / `≤5 ms` p99 | **`1.626 ms`** med / **`2.955 ms`** p99 |
| Isolated AVX2 CAS (`648×204` / `1024×320`, `strength=0.35`) | Low latency, `0` allocs | **`155.7 µs`** (`6.48×` vs scalar) / **`391.8 µs`** (`7.03×` vs scalar), **`0`** allocs |
| Steady-state repeated render allocations (`n=50`) | `0` allocs | **`0`** allocs (`0 B`) |
| Private RAM (`64× 128×128` icons + `600` burst renders / Dashboard open) | `≤32 MiB`, no growth | **`15.89 MiB`** (`+0.00 MiB` bursts) / **`24.75 MiB`** dashboard active (`24.95 MiB` peak commit) |

---

## Testing & Benchmarks

```powershell
# Lint (zero warnings)
cargo clippy --all-targets -- -D warnings

# Unit & integration tests (no VR headset required)
cargo test --lib --test integration

# Release benchmark (isolated CAS + multi-profile raster + memory qualification)
cargo bench --bench render_benchmark

# Build & package portable Windows x64 release zip + SHA256SUMS.txt (includes required licenses)
.\packaging\package-release.ps1
```

---

## Repository Structure

```text
├── Cargo.toml
├── build.rs
├── src/
│   ├── main.rs               # CLI, auto-identity relaunch, daemon entrypoints
│   ├── app.rs                # Event-driven coordinator (NotificationApp<P: VrPresenter>)
│   ├── config.rs             # RON configuration & validation
│   ├── scheduler.rs          # Reactive fade/expiration/health-check timer scheduling
│   ├── notification/         # Notification model, bounded LRU icon cache, queue, filtering
│   ├── platform/             # Windows WinRT UserNotificationListener & sparse package identity
│   ├── ui/                   # Accessible VR card layout & NexaEngine CPU + AVX2 CAS renderer
│   └── vr/                   # SteamVR OpenVR overlay presenter & headless presenter
├── packaging/
│   ├── package-release.ps1   # Portable Windows x64 release archive + SHA-256 bundler
│   ├── windows/              # AppxManifest, exe manifest, MSIX packaging helper script
│   └── steamvr/              # SteamVR application manifest for optional auto-launch
├── tests/integration.rs      # End-to-end headless & resilience tests
├── benches/render_benchmark.rs
└── docs/
    ├── architecture.md
    ├── performance.md
    └── known-limitations.md
```

---

## Documentation

- [Architecture](docs/architecture.md)
- [Performance & Measurements](docs/performance.md)
- [Known Limitations](docs/known-limitations.md)

## Credits

- Powered by **NexaEngine Embedded**
- Development, engineering, and auditing assisted by **Gemini 4 Neon** and **Gemini 4 Helium**

## License

Dual-licensed under **MIT OR Apache-2.0** ([LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE)).
The embedded fallback font (`NotoSansJP-VariableFont_wght.ttf`) is licensed under **SIL Open Font License 1.1** ([OFL-NotoSansJP.txt](vendor/nexa-engine/assets/fonts/OFL-NotoSansJP.txt)), which is bundled automatically in release archives created by `packaging/package-release.ps1`.
