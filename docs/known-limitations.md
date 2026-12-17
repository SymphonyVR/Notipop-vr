# VR Notification System — Known Limitations

## 1. Windows Package Identity (Automatic on First Launch)

WinRT `UserNotificationListener` requires Windows Package Identity. `vr-notifications.exe` handles this **automatically on first launch** (and automatically updates it if you move the executable):

- When launched without Package Identity, it writes the embedded `AppxManifest.xml` + minimal assets into `%LOCALAPPDATA%\vr-notifications\identity\`, registers the sparse package via WinRT `PackageManager::RegisterPackageByUriAsync` (`DeveloperMode = true`, zero certificates, zero admin/UAC, zero `makeappx`/`signtool`), and relaunches itself once so Windows attaches Package Identity immediately.
- Prerequisite: Windows **Developer Mode** enabled (`Settings -> System -> For developers -> Developer Mode`).
- To remove the registered identity later, run `vr-notifications.exe --unregister-identity`.
- For non-Developer-Mode distribution machines, `packaging/windows/register-sparse-package.ps1` remains available to pack and sign a `.msix` sparse package.

## 2. NexaEngine Embedded Interim Integration

Because `NexaEngine` source code was intentionally kept unmodified while R4 stabilization completes:

- `vr-notifications` currently links `nexa-render-core` and `nexa-render-cpu` directly rather than a dedicated `nexa-embedded` facade crate.
- `nexa-render-cpu` currently pulls `winit` and `softbuffer` as Cargo dependencies (even though `vr-notifications` never creates a window, event loop, or softbuffer surface).
- `nexa-render-cpu` composites into an opaque `0x00RRGGBB` word buffer; transparent rounded-card alpha masking and anti-aliased rim borders are applied in `src/ui/render.rs::swizzle_rounded_rgba8` with zero halos. When NexaEngine R4 exposes native transparent offscreen RGBA8 targets, this pass can be simplified directly.
- `nexa-render-cpu::ProvisionalTextRect` currently shapes unbounded single lines without box clipping; `src/ui/layout.rs` enforces conservative visual-cell wrapping and ellipsis truncation. Pathological all-wide-ASCII strings (e.g., 40 consecutive `'W'` characters) may still slightly exceed the heuristic cell budget until `nexa-render-cpu` exposes exact box width clipping/wrapping.

## 3. SteamVR OpenVR Build & Runtime Notes

- `openvr_sys 2.1.4` compiles OpenVR's C++ stub via CMake. `.cargo/config.toml` sets `CMAKE_GENERATOR = "NMake Makefiles"` (avoiding CMake 3.31 vs Visual Studio 18 2026 generator mismatches), and `[profile.dev.package.openvr_sys] opt-level = 2` ensures MSVC links against the release CRT (`/MD`) cleanly in both debug and release builds.
- CPU `SetOverlayRaw` submission is used initially to avoid owning a dedicated GPU device/context; if live HMD testing shows any compositor latency regression, native GPU texture submission (`SetOverlayTexture`) can be benchmarked in a follow-up phase.
- `OverlayConfig.premultiplied_alpha` defaults to `false` (straight RGBA8) and propagates to `IVROverlay::SetOverlayFlag(VROverlayFlags_IsPremultiplied, ...)`; toggle to `true` in `vr-notifications.ron` if testing premultiplied compositor blending on specific headsets.

## 4. Platform Scope

- Windows (`UserNotificationListener`) is implemented first; Linux D-Bus notification capture and future NexaEngine VR Edition integration are deferred per the development plan.
- No interactive dashboard, controller input, reply actions, or persistent notification history are included in this initial release.
