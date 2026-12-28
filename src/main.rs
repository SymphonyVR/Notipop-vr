use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
#[cfg(feature = "steamvr")]
use std::time::Duration;
use std::time::{Instant, SystemTime};

use vr_notifications::app::NotificationApp;
use vr_notifications::config::AppConfig;
use vr_notifications::notification::{AppIcon, Notification, NotificationId};
use vr_notifications::platform::{ListenerBackendPreference, PlatformEvent};
use vr_notifications::ui::{
    DASHBOARD_HEIGHT, DASHBOARD_WIDTH, DashboardRenderer, DashboardState,
    EmbeddedNotificationRenderer,
};
use vr_notifications::vr::{HeadlessPresenter, VrPresenter};

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn default_config_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let primary = dir.join("notipop-vr.ron");
        if primary.exists() {
            return primary;
        }
        let legacy = dir.join("vr-notifications.ron");
        if legacy.exists() {
            return legacy;
        }
        return primary;
    }
    PathBuf::from("notipop-vr.ron")
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config_path = default_config_path();
    let mut mode = Mode::Daemon;
    let mut cli_backend_override: Option<ListenerBackendPreference> = None;
    let mut identity_relaunched = false;
    let mut just_applied_version: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                print_help();
                return Ok(());
            }
            "--version" | "-V" => {
                println!("notipop-vr {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--identity-relaunched" => {
                identity_relaunched = true;
            }
            "--update-just-applied" => {
                i += 1;
                let ver = args
                    .get(i)
                    .ok_or_else(|| "--update-just-applied requires a version string".to_owned())?;
                github_auto_updater::apply::validate_version_str(ver)?;
                just_applied_version = Some(ver.clone());
            }
            "--listener-backend" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "--listener-backend requires auto, winrt, or wpndb".to_owned())?;
                cli_backend_override = Some(match val.to_ascii_lowercase().as_str() {
                    "auto" => ListenerBackendPreference::Auto,
                    "winrt" => ListenerBackendPreference::WinRt,
                    "wpndb" => ListenerBackendPreference::WpnDb,
                    other => {
                        return Err(format!(
                            "unknown --listener-backend `{other}` (expected auto, winrt, or wpndb)"
                        ));
                    }
                });
            }
            "--unregister-identity" => {
                mode = Mode::UnregisterIdentity;
            }
            "--config" => {
                i += 1;
                let path = args
                    .get(i)
                    .ok_or_else(|| "--config requires a file path".to_owned())?;
                config_path = PathBuf::from(path);
            }
            "--write-default-config" => {
                i += 1;
                let path = args
                    .get(i)
                    .ok_or_else(|| "--write-default-config requires a file path".to_owned())?;
                mode = Mode::WriteDefaultConfig(PathBuf::from(path));
            }
            "--render-preview" => {
                i += 1;
                let path = args
                    .get(i)
                    .ok_or_else(|| "--render-preview requires an output PNG path".to_owned())?;
                mode = Mode::RenderPreview(PathBuf::from(path));
            }
            "--render-dashboard-preview" => {
                i += 1;
                let path = args.get(i).ok_or_else(|| {
                    "--render-dashboard-preview requires an output PNG path".to_owned()
                })?;
                mode = Mode::RenderDashboardPreview(PathBuf::from(path));
            }
            "--probe-windows" => {
                mode = Mode::ProbeWindows;
            }
            "--probe-steamvr" => {
                mode = Mode::ProbeSteamVr;
            }
            "--dry-run" => {
                mode = Mode::DryRun;
            }
            "--register-steamvr-autostart" => {
                mode = Mode::SetAutostart(true);
            }
            "--unregister-steamvr-autostart" => {
                mode = Mode::SetAutostart(false);
            }
            other => {
                return Err(format!("unknown argument `{other}` (use --help for usage)"));
            }
        }
        i += 1;
    }

    // Modes that do not require parsing user RON config run before `load_or_default`,
    // so a malformed config file never blocks `--unregister-identity` or `--write-default-config`.
    match mode {
        Mode::WriteDefaultConfig(path) => {
            AppConfig::default()
                .validated()
                .save(&path)
                .map_err(|e| e.to_string())?;
            println!("Wrote default RON configuration to {}", path.display());
            return Ok(());
        }
        Mode::UnregisterIdentity => return run_unregister_identity(),
        _ => {}
    }

    let mut config = AppConfig::load_or_default(&config_path).map_err(|e| e.to_string())?;
    let backend_pref = cli_backend_override.unwrap_or(config.behavior.listener_backend);
    let strict_backend =
        cli_backend_override.is_some_and(|m| m != ListenerBackendPreference::Auto);
    if let Some(override_mode) = cli_backend_override {
        config.behavior.listener_backend = override_mode;
    }

    match mode {
        Mode::WriteDefaultConfig(_) | Mode::UnregisterIdentity => unreachable!(),
        Mode::RenderPreview(path) => run_render_preview(&config, &path),
        Mode::RenderDashboardPreview(path) => run_render_dashboard_preview(&config, &path),
        Mode::ProbeWindows => {
            if ensure_windows_identity_if_needed(
                &args,
                identity_relaunched,
                backend_pref,
                strict_backend,
            )? {
                return Ok(());
            }
            run_probe_windows(backend_pref, strict_backend)
        }
        Mode::ProbeSteamVr => run_probe_steamvr(&config),
        Mode::SetAutostart(enable) => run_set_autostart(&config, enable),
        Mode::DryRun => {
            if ensure_windows_identity_if_needed(
                &args,
                identity_relaunched,
                backend_pref,
                strict_backend,
            )? {
                return Ok(());
            }
            run_daemon_headless(
                config,
                config_path,
                backend_pref,
                strict_backend,
                just_applied_version,
            )
        }
        Mode::Daemon => {
            #[cfg(target_os = "windows")]
            if is_daemon_already_running() {
                println!("Notipop-VR is already running.");
                return Ok(());
            }
            if ensure_windows_identity_if_needed(
                &args,
                identity_relaunched,
                backend_pref,
                strict_backend,
            )? {
                return Ok(());
            }
            run_daemon_steamvr(
                config,
                config_path,
                backend_pref,
                strict_backend,
                just_applied_version,
            )
        }
    }
}

enum Mode {
    Daemon,
    DryRun,
    ProbeWindows,
    ProbeSteamVr,
    RenderPreview(PathBuf),
    RenderDashboardPreview(PathBuf),
    WriteDefaultConfig(PathBuf),
    SetAutostart(bool),
    UnregisterIdentity,
}

fn print_help() {
    println!(
        "Notipop-VR (notipop-vr) — Lightweight VR notification forwarder (NexaEngine Embedded)\n\
         \n\
         USAGE:\n\
           notipop-vr [OPTIONS]\n\
         \n\
         OPTIONS:\n\
           --config <PATH>                  Load/save RON config (default: <exe_dir>/notipop-vr.ron)\n\
           --write-default-config <PATH>    Write default RON config and exit\n\
           --listener-backend <MODE>        Windows listener: auto (default), winrt, or wpndb\n\
           --render-preview <OUT.png>       Render sample notification card via NexaEngine CPU\n\
           --render-dashboard-preview <PNG> Render SteamVR dashboard settings panel preview PNG\n\
           --probe-windows                  Verify Windows listener backend, access, and icon diagnostics\n\
           --probe-steamvr                  Connect to SteamVR and submit a sample rendered overlay card\n\
           --dry-run                        Run Windows listener without SteamVR (headless presenter)\n\
           --register-steamvr-autostart     Register SteamVR application manifest auto-launch\n\
           --unregister-steamvr-autostart   Disable SteamVR application manifest auto-launch\n\
           --unregister-identity            Remove auto-registered Windows Package Identity\n\
           -V, --version                    Show version\n\
           -h, --help                       Show this help"
    );
}

fn sample_notification() -> (Notification, AppIcon) {
    let notif = Notification {
        id: NotificationId(1),
        app_id: "com.squirrel.Discord.Discord".into(),
        app_name: "Discord".into(),
        title: "Alex".into(),
        body: "Are you joining us in VR tonight? Room opens in 5 minutes.".into(),
        created_at: SystemTime::now(),
        icon_key: None,
    };
    // Synthesize a crisp 192x192 rounded avatar/badge icon matching the enlarged VR icon box.
    let size = 192u32;
    let center = (size as f32) * 0.5 - 0.5;
    let radius = (size as f32) * 0.46;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = dx.hypot(dy);
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            let off = ((y * size + x) * 4) as usize;
            if cov > 0.0 {
                let a = (cov * 255.0 + 0.5) as u8;
                // Soft blurple disc with a crisp white inner chat glyph bar.
                let in_glyph = (54..138).contains(&x) && (66..114).contains(&y);
                let in_tail = (66..90).contains(&x) && (114..132).contains(&y);
                if in_glyph || in_tail {
                    rgba[off..off + 4].copy_from_slice(&[248, 250, 252, a]);
                } else {
                    rgba[off..off + 4].copy_from_slice(&[88, 101, 242, a]);
                }
            }
        }
    }
    let icon = AppIcon::from_rgba8(size, size, &rgba, 1).expect("valid sample icon");
    (notif, icon)
}

fn run_render_preview(config: &AppConfig, path: &Path) -> Result<(), String> {
    // Export standalone PNG previews in straight alpha for standard viewers.
    let mut preview_overlay = config.overlay.clone();
    preview_overlay.premultiplied_alpha = false;
    let mut renderer = EmbeddedNotificationRenderer::new(&preview_overlay);
    let (notif, icon) = sample_notification();

    // Warm pass + measured second pass so user sees both cold and warm times.
    let _ = renderer.render_notification(&notif, Some(&icon), SystemTime::now());
    let cold_ms = renderer.stats().last_render_duration.as_secs_f64() * 1000.0;

    let _ = renderer.render_notification(&notif, Some(&icon), SystemTime::now());
    let stats = renderer.stats();
    let warm_ms = stats.last_render_duration.as_secs_f64() * 1000.0;

    renderer.save_preview_png(path)?;
    println!(
        "Rendered {}x{} RGBA8 ({} bytes) preview to {} (cold: {:.2} ms, warm: {:.2} ms)",
        stats.width,
        stats.height,
        stats.rgba_payload_bytes,
        path.display(),
        cold_ms,
        warm_ms
    );
    Ok(())
}

fn run_render_dashboard_preview(config: &AppConfig, path: &Path) -> Result<(), String> {
    let mut state = DashboardState::new(config);
    state.on_enter_tab();
    let mut renderer = DashboardRenderer::new();
    let t0 = Instant::now();
    let bytes = renderer.render(
        &state,
        config,
        config,
        (config.overlay.width_px, config.overlay.height_px),
    );
    let render_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let payload_len = bytes.len();
    renderer.save_preview_png(path)?;
    println!(
        "Rendered dashboard {}x{} RGBA8 ({} bytes) preview to {} ({:.2} ms)",
        DASHBOARD_WIDTH,
        DASHBOARD_HEIGHT,
        payload_len,
        path.display(),
        render_ms
    );
    Ok(())
}

fn ensure_windows_identity_if_needed(
    original_args: &[String],
    already_relaunched: bool,
    preference: ListenerBackendPreference,
    strict_preference: bool,
) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        if preference == ListenerBackendPreference::WpnDb {
            return Ok(false);
        }
        if vr_notifications::platform::windows::current_package_full_name().is_some() {
            return Ok(false);
        }
        let strict_winrt = strict_preference && preference == ListenerBackendPreference::WinRt;
        if already_relaunched {
            if strict_winrt {
                return Err(
                    "Windows Package Identity is still inactive after automatic registration.\n\
                     Check that Windows Developer Mode is enabled (Settings -> System -> For developers), \
                     or run with `--listener-backend auto` / `--listener-backend wpndb`."
                        .to_owned(),
                );
            }
            eprintln!(
                "warning: Windows Package Identity remained inactive after registration; \
                 falling back to portable wpndatabase.db listener."
            );
            return Ok(false);
        }

        // Only attempt unsigned Developer-Mode sparse registration when Windows Developer Mode is
        // enabled (or when `--listener-backend winrt` was explicitly passed on the CLI); otherwise
        // skip directly to `wpndb` with zero disk writes, zero relaunch, and zero Dev Mode requirement.
        if !strict_winrt && !vr_notifications::platform::windows::is_developer_mode_enabled() {
            return Ok(false);
        }

        println!("First-time setup: registering Windows Package Identity (Developer Mode)...");
        if let Err(err) =
            vr_notifications::platform::windows::register_sparse_identity_for_current_exe()
        {
            if strict_winrt {
                return Err(err.to_string());
            }
            eprintln!(
                "warning: Windows Package Identity registration failed ({err}); \
                 falling back to portable wpndatabase.db listener."
            );
            return Ok(false);
        }

        // Windows attaches Package Identity at process creation time, so relaunch ourselves once
        // inheriting stdio and forwarding the child's exact exit code.
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut cmd = std::process::Command::new(exe);
        cmd.args(original_args);
        cmd.arg("--identity-relaunched");

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) if !strict_winrt => {
                eprintln!(
                    "warning: failed to relaunch with Package Identity ({e}); \
                     falling back to portable wpndatabase.db listener."
                );
                return Ok(false);
            }
            Err(e) => return Err(format!("failed to relaunch with Package Identity: {e}")),
        };

        // Ignore Ctrl+C / Ctrl+Break in the waiting parent so the relaunched child can run
        // graceful shutdown (`SteamVrOverlay::shutdown` + WinRT cleanup) before the parent exits.
        let _ctrl_guard = ParentCtrlIgnoreGuard::install();

        let status = child
            .wait()
            .map_err(|e| format!("failed waiting for relaunched process: {e}"))?;
        if !status.success() {
            std::process::exit(status.code().unwrap_or(1));
        }
        Ok(true)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (original_args, already_relaunched, preference, strict_preference);
        Ok(false)
    }
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn parent_ignore_ctrl(ctrl_type: u32) -> windows::core::BOOL {
    use windows::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
    windows::core::BOOL(i32::from(
        ctrl_type == CTRL_C_EVENT || ctrl_type == CTRL_BREAK_EVENT,
    ))
}

#[cfg(target_os = "windows")]
struct ParentCtrlIgnoreGuard;

#[cfg(target_os = "windows")]
impl ParentCtrlIgnoreGuard {
    fn install() -> Self {
        use windows::Win32::System::Console::SetConsoleCtrlHandler;
        // SAFETY: `parent_ignore_ctrl` has exact `PHANDLER_ROUTINE` ABI and performs no unsafe memory access.
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(parent_ignore_ctrl), true);
        }
        Self
    }
}

#[cfg(target_os = "windows")]
impl Drop for ParentCtrlIgnoreGuard {
    fn drop(&mut self) {
        use windows::Win32::System::Console::SetConsoleCtrlHandler;
        // SAFETY: Paired 1:1 with `SetConsoleCtrlHandler(Some(parent_ignore_ctrl), true)`.
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(parent_ignore_ctrl), false);
        }
    }
}

fn run_unregister_identity() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let removed = vr_notifications::platform::windows::unregister_sparse_identity()
            .map_err(|e| e.to_string())?;
        if removed {
            println!("Unregistered NexaVR.Notifications Windows Package Identity.");
        } else {
            println!("NexaVR.Notifications Windows Package Identity was not registered.");
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("Windows Package Identity is only applicable on Windows".to_owned())
    }
}

fn run_probe_windows(
    preference: ListenerBackendPreference,
    strict_preference: bool,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        match vr_notifications::platform::windows::probe_windows_notifications(
            preference,
            strict_preference,
        ) {
            Ok(report) => {
                println!("Listener Backend:         {}", report.backend.as_str());
                println!(
                    "Windows Developer Mode:   {}",
                    if report.developer_mode_enabled {
                        "Enabled"
                    } else {
                        "Disabled"
                    }
                );
                println!(
                    "Windows Package Identity: {}",
                    report.package_full_name.as_deref().unwrap_or("<none>")
                );
                println!("Notification Access:      {:?}", report.access_status);
                println!("Active Toast Count:       {}", report.active_toast_count);
                if !report.logo_samples.is_empty() {
                    println!("App Logo Diagnostics (privacy-safe, up to 8 distinct apps):");
                    for entry in &report.logo_samples {
                        println!("  - {} => {}", entry.app_id, entry.status);
                    }
                }
                Ok(())
            }
            Err(err) => Err(err.to_string()),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (preference, strict_preference);
        Err("Windows notification probe is only supported on Windows".to_owned())
    }
}

fn run_probe_steamvr(config: &AppConfig) -> Result<(), String> {
    #[cfg(feature = "steamvr")]
    {
        use vr_notifications::vr::steamvr::SteamVrOverlay;

        println!(
            "SteamVR runtime installed: {}",
            SteamVrOverlay::is_runtime_installed()
        );
        println!(
            "HMD present:               {}",
            SteamVrOverlay::is_hmd_present()
        );

        let mut overlay = SteamVrOverlay::new();
        let mut probe_overlay = config.overlay.clone();
        if overlay.prefers_premultiplied_overlay_alpha() {
            probe_overlay.premultiplied_alpha = true;
        }
        overlay
            .try_connect(&probe_overlay)
            .map_err(|e| e.to_string())?;

        let mut renderer = if probe_overlay.auto_match_hmd_ppd
            && let Some((hw, hh)) = overlay.recommended_overlay_resolution(&probe_overlay)
        {
            EmbeddedNotificationRenderer::new_for_hmd(hw, hh, &probe_overlay)
        } else {
            EmbeddedNotificationRenderer::new(&probe_overlay)
        };
        let (notif, icon) = sample_notification();
        let (w, h) = renderer.dimensions();
        let rgba = renderer.render_notification(&notif, Some(&icon), SystemTime::now());

        overlay.submit_rgba8(w, h, rgba).map_err(|e| e.to_string())?;
        overlay
            .set_alpha(probe_overlay.opacity)
            .map_err(|e| e.to_string())?;
        overlay.show().map_err(|e| e.to_string())?;

        println!(
            "SteamVR overlay active ({w}x{h}, {:.2} m wide, curvature {:.2}, CAS {:.2}). Displaying sample card for 6 seconds...",
            probe_overlay.physical_width_meters,
            probe_overlay.curvature,
            probe_overlay.sharpen_strength
        );
        std::thread::sleep(Duration::from_secs(6));
        overlay.hide().map_err(|e| e.to_string())?;
        overlay.shutdown();
        println!("SteamVR overlay probe completed cleanly.");
        Ok(())
    }
    #[cfg(not(feature = "steamvr"))]
    {
        let _ = config;
        Err("Binary was built without the `steamvr` feature".to_owned())
    }
}

fn run_set_autostart(config: &AppConfig, enable: bool) -> Result<(), String> {
    #[cfg(feature = "steamvr")]
    {
        use vr_notifications::vr::steamvr::SteamVrOverlay;

        let mut overlay = SteamVrOverlay::new();
        overlay
            .try_connect(&config.overlay)
            .map_err(|e| e.to_string())?;
        overlay
            .set_autostart_enabled_impl(enable)
            .map_err(|e| e.to_string())?;
        overlay.shutdown();
        println!(
            "SteamVR autostart {} for current executable",
            if enable { "enabled" } else { "disabled" }
        );
        Ok(())
    }
    #[cfg(not(feature = "steamvr"))]
    {
        let _ = (config, enable);
        Err("Binary was built without the `steamvr` feature".to_owned())
    }
}

fn run_daemon_headless(
    config: AppConfig,
    config_path: PathBuf,
    preference: ListenerBackendPreference,
    strict_preference: bool,
    just_applied_version: Option<String>,
) -> Result<(), String> {
    let presenter = HeadlessPresenter::new_connected();
    let _ = run_daemon_with_presenter(
        config,
        config_path,
        presenter,
        preference,
        strict_preference,
        just_applied_version,
        false,
    )?;
    Ok(())
}

fn run_daemon_steamvr(
    config: AppConfig,
    config_path: PathBuf,
    preference: ListenerBackendPreference,
    strict_preference: bool,
    just_applied_version: Option<String>,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let single_instance = {
        let Some(guard) = acquire_single_instance_guard()? else {
            println!("Notipop-VR is already running.");
            return Ok(());
        };
        Some(guard)
    };
    #[cfg(target_os = "windows")]
    let mut single_instance = single_instance;

    // Always clean stale `.old`/`.new` backups; only auto-apply staged updates when BOTH user
    // config enables auto-updates AND hybrid signing keys are pinned (fail closed).
    // Hold the single-instance mutex through the popup, extraction, and NTFS swap, dropping it
    // only immediately before launching the updated binary.
    if let Ok(exe_path) = std::env::current_exe() {
        github_auto_updater::cleanup_old_backups(&exe_path);
        if config.updates.enabled && vr_notifications::updater::hybrid_signing_keys_configured() {
            let apply_auth = vr_notifications::updater::apply_auth_policy();
            if let Some(pending) = github_auto_updater::check_pending_update_verified(
                &exe_path,
                env!("CARGO_PKG_VERSION"),
                &apply_auth,
            ) && just_applied_version.as_deref() != Some(pending.version.as_str())
            {
                let res = vr_notifications::updater::install_and_restart_with_popup_before_relaunch(
                    &exe_path,
                    &pending,
                    || {
                        #[cfg(target_os = "windows")]
                        drop(single_instance.take());
                    },
                );
                match res {
                    Ok(()) => return Ok(()),
                    Err(err) => {
                        eprintln!("warning: pending update apply skipped: {err}");
                        #[cfg(target_os = "windows")]
                        if single_instance.is_none() {
                            single_instance = acquire_single_instance_guard()?;
                            if single_instance.is_none() {
                                println!("Notipop-VR is already running.");
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }
    }

    #[cfg(feature = "steamvr")]
    {
        let presenter = vr_notifications::vr::steamvr::SteamVrOverlay::new();
        let pending_install = run_daemon_with_presenter(
            config,
            config_path,
            presenter,
            preference,
            strict_preference,
            just_applied_version,
            true,
        )?;
        if let Some((pending, exe)) = pending_install
            && let Err(err) =
                vr_notifications::updater::install_and_restart_with_popup_before_relaunch(
                    &exe,
                    &pending,
                    || {
                        #[cfg(target_os = "windows")]
                        drop(single_instance.take());
                    },
                )
        {
            eprintln!("error: failed to apply update in-place: {err}");
        }
        #[cfg(target_os = "windows")]
        drop(single_instance.take());
        Ok(())
    }
    #[cfg(not(feature = "steamvr"))]
    {
        #[cfg(target_os = "windows")]
        let _ = &single_instance;
        run_daemon_headless(
            config,
            config_path,
            preference,
            strict_preference,
            just_applied_version,
        )
    }
}

#[cfg(target_os = "windows")]
struct SingleInstanceGuard(*mut std::ffi::c_void);

#[cfg(target_os = "windows")]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned Win32 mutex handle returned by `CreateMutexW` and closed once.
            unsafe {
                let _ = kernel32_mutex::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod kernel32_mutex {
    use std::ffi::c_void;

    pub const ERROR_ALREADY_EXISTS: u32 = 183;
    pub const SYNCHRONIZE: u32 = 0x0010_0000;
    pub const DAEMON_MUTEX_NAME: &str = "Local\\NexaVR.Notifications.Daemon.SingleInstance\0";

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn CreateMutexW(
            lp_mutex_attributes: *const c_void,
            b_initial_owner: i32,
            lp_name: *const u16,
        ) -> *mut c_void;
        pub fn OpenMutexW(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            lp_name: *const u16,
        ) -> *mut c_void;
        pub fn CloseHandle(h_object: *mut c_void) -> i32;
        pub fn GetLastError() -> u32;
        pub fn SetLastError(dw_err_code: u32);
    }
}

#[cfg(target_os = "windows")]
fn is_daemon_already_running() -> bool {
    let name: Vec<u16> = kernel32_mutex::DAEMON_MUTEX_NAME.encode_utf16().collect();
    // SAFETY: `name` is NUL-terminated UTF-16; `OpenMutexW` returns null if mutex does not exist.
    let handle = unsafe { kernel32_mutex::OpenMutexW(kernel32_mutex::SYNCHRONIZE, 0, name.as_ptr()) };
    if handle.is_null() {
        return false;
    }
    // SAFETY: `handle` is non-null and owned by this call; release immediately.
    unsafe {
        let _ = kernel32_mutex::CloseHandle(handle);
    }
    true
}

#[cfg(target_os = "windows")]
fn acquire_single_instance_guard() -> Result<Option<SingleInstanceGuard>, String> {
    let name: Vec<u16> = kernel32_mutex::DAEMON_MUTEX_NAME.encode_utf16().collect();
    // SAFETY: Clear any stale thread-local Win32 error before `CreateMutexW`, which uses
    // `ERROR_ALREADY_EXISTS` to distinguish opening an existing mutex from creating a new one.
    unsafe {
        kernel32_mutex::SetLastError(0);
    }
    // SAFETY: `name` is NUL-terminated UTF-16; null security attributes use default process DACL.
    let handle = unsafe { kernel32_mutex::CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    // SAFETY: `GetLastError` immediately inspects the result of `CreateMutexW` on this thread.
    let last_err = unsafe { kernel32_mutex::GetLastError() };
    if handle.is_null() {
        return Err(format!(
            "failed to create single-instance mutex (Win32 error {last_err})"
        ));
    }
    if last_err == kernel32_mutex::ERROR_ALREADY_EXISTS {
        // SAFETY: `handle` is non-null and owned by this call; release before exiting cleanly.
        unsafe {
            let _ = kernel32_mutex::CloseHandle(handle);
        }
        return Ok(None);
    }
    Ok(Some(SingleInstanceGuard(handle)))
}

fn run_daemon_with_presenter<P: VrPresenter>(
    config: AppConfig,
    config_path: PathBuf,
    presenter: P,
    preference: ListenerBackendPreference,
    strict_preference: bool,
    just_applied_version: Option<String>,
    enable_startup_update_check: bool,
) -> Result<Option<(github_auto_updater::PendingUpdate, PathBuf)>, String> {
    // Bounded queue (64 slots) limits peak in-flight notification memory under bursts.
    let (tx, rx) = mpsc::sync_channel::<PlatformEvent>(64);
    let stop = install_shutdown_signal(tx.clone());
    let mut app = NotificationApp::new(config, presenter, Instant::now());
    app.set_config_path(config_path);
    let current_exe = std::env::current_exe().ok();
    if let Some(ref exe) = current_exe {
        app.set_updater_context(
            tx.clone(),
            exe.clone(),
            env!("CARGO_PKG_VERSION").to_owned(),
            just_applied_version,
        );
    }
    if stop.load(Ordering::Acquire) {
        app.shutdown();
        println!("Notipop-VR shut down cleanly.");
        return Ok(None);
    }

    #[cfg(target_os = "windows")]
    let listener = {
        let l =
            vr_notifications::platform::windows::WindowsNotificationListener::start_with_preference(
                tx,
                app.cached_icon_apps_handle(),
                false,
                preference,
                strict_preference,
            )
            .map_err(|e| e.to_string())?;
        app.set_listener_control(l.command_sender(), l.initial_status());
        l
    };

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (tx, preference, strict_preference);
        return Err("OS notification listener is currently implemented for Windows only".to_owned());
    }

    if stop.load(Ordering::Acquire) {
        drop(listener);
        app.shutdown();
        println!("Notipop-VR shut down cleanly.");
        return Ok(None);
    }

    println!(
        "Notipop-VR running [{}] (event-driven, zero idle renders). Press Ctrl+C to exit.",
        listener.active_backend().as_str()
    );
    if enable_startup_update_check {
        app.trigger_startup_update_check();
    }
    app.run_event_loop(&rx, &stop);
    drop(listener);
    if let (Some(pending), Some(exe)) = (app.take_pending_install(), current_exe) {
        return Ok(Some((pending, exe)));
    }
    println!("Notipop-VR shut down cleanly.");
    Ok(None)
}

static SHUTDOWN_FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();
static SHUTDOWN_WAKE: OnceLock<mpsc::SyncSender<PlatformEvent>> = OnceLock::new();

fn install_shutdown_signal(wake_tx: mpsc::SyncSender<PlatformEvent>) -> Arc<AtomicBool> {
    let flag = SHUTDOWN_FLAG
        .get_or_init(|| Arc::new(AtomicBool::new(false)))
        .clone();
    flag.store(false, Ordering::Release);
    let _ = SHUTDOWN_WAKE.set(wake_tx);

    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::Console::SetConsoleCtrlHandler;
        use windows::core::BOOL;

        unsafe extern "system" fn console_handler(_ctrl_type: u32) -> BOOL {
            if let Some(flag) = SHUTDOWN_FLAG.get()
                && flag.swap(true, Ordering::AcqRel)
            {
                // Second Ctrl+C / Close while already shutting down: let Windows
                // terminate immediately instead of hanging on a blocked OS/VR call.
                return BOOL(0);
            }
            if let Some(tx) = SHUTDOWN_WAKE.get() {
                // Non-blocking wakeup ensures `recv_timeout` exits immediately on Ctrl+C / Close.
                let _ = tx.try_send(PlatformEvent::ShutdownRequested);
            }
            BOOL(1)
        }

        // SAFETY: `console_handler` has the exact `PHANDLER_ROUTINE` ABI and uses only
        // lock-free atomic swap + non-blocking `SyncSender::try_send`.
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(console_handler), true);
        }
    }

    flag
}
