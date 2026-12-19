use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
#[cfg(feature = "steamvr")]
use std::time::Duration;
use std::time::{Instant, SystemTime};

use vr_notifications::app::NotificationApp;
use vr_notifications::config::AppConfig;
use vr_notifications::notification::{AppIcon, Notification, NotificationId};
use vr_notifications::platform::PlatformEvent;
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
        return dir.join("vr-notifications.ron");
    }
    PathBuf::from("vr-notifications.ron")
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config_path = default_config_path();
    let mut mode = Mode::Daemon;
    let mut identity_relaunched = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                print_help();
                return Ok(());
            }
            "--version" | "-V" => {
                println!("vr-notifications {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--identity-relaunched" => {
                identity_relaunched = true;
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

    let config = AppConfig::load_or_default(&config_path).map_err(|e| e.to_string())?;

    match mode {
        Mode::WriteDefaultConfig(_) | Mode::UnregisterIdentity => unreachable!(),
        Mode::RenderPreview(path) => run_render_preview(&config, &path),
        Mode::RenderDashboardPreview(path) => run_render_dashboard_preview(&config, &path),
        Mode::ProbeWindows => {
            if ensure_windows_identity_or_relaunch(&args, identity_relaunched)? {
                return Ok(());
            }
            run_probe_windows()
        }
        Mode::ProbeSteamVr => run_probe_steamvr(&config),
        Mode::SetAutostart(enable) => run_set_autostart(&config, enable),
        Mode::DryRun => {
            if ensure_windows_identity_or_relaunch(&args, identity_relaunched)? {
                return Ok(());
            }
            run_daemon_headless(config, config_path)
        }
        Mode::Daemon => {
            #[cfg(target_os = "windows")]
            if is_daemon_already_running() {
                println!("VR Notification System is already running.");
                return Ok(());
            }
            if ensure_windows_identity_or_relaunch(&args, identity_relaunched)? {
                return Ok(());
            }
            run_daemon_steamvr(config, config_path)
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
        "vr-notifications — Lightweight VR notification forwarder (NexaEngine Embedded)\n\
         \n\
         USAGE:\n\
           vr-notifications [OPTIONS]\n\
         \n\
         OPTIONS:\n\
           --config <PATH>                  Load/save RON config (default: <exe_dir>/vr-notifications.ron)\n\
           --write-default-config <PATH>    Write default RON config and exit\n\
           --render-preview <OUT.png>       Render sample notification card via NexaEngine CPU\n\
           --render-dashboard-preview <PNG> Render SteamVR dashboard settings panel preview PNG\n\
           --probe-windows                  Phase 0 probe: verify Windows Package Identity & WinRT listener\n\
           --probe-steamvr                  Phase 0/3 probe: submit rendered card to SteamVR overlay\n\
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
    let mut renderer = EmbeddedNotificationRenderer::new(&config.overlay);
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

fn ensure_windows_identity_or_relaunch(
    original_args: &[String],
    already_relaunched: bool,
) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        if vr_notifications::platform::windows::current_package_full_name().is_some() {
            return Ok(false);
        }
        if already_relaunched {
            return Err(
                "Windows Package Identity is still inactive after automatic registration.\n\
                 Check that Windows Developer Mode is enabled (Settings -> System -> For developers)."
                    .to_owned(),
            );
        }

        println!("First-time setup: registering Windows Package Identity automatically...");
        vr_notifications::platform::windows::register_sparse_identity_for_current_exe()
            .map_err(|e| e.to_string())?;

        // Windows attaches Package Identity at process creation time, so relaunch ourselves once
        // inheriting stdio and forwarding the child's exact exit code.
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut cmd = std::process::Command::new(exe);
        cmd.args(original_args);
        cmd.arg("--identity-relaunched");

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to relaunch with Package Identity: {e}"))?;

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
        let _ = (original_args, already_relaunched);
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

fn run_probe_windows() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        match vr_notifications::platform::windows::probe_windows_notifications() {
            Ok(report) => {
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
        overlay
            .try_connect(&config.overlay)
            .map_err(|e| e.to_string())?;

        let mut renderer = if config.overlay.auto_match_hmd_ppd
            && let Some((hw, hh)) = overlay.recommended_overlay_resolution(&config.overlay)
        {
            EmbeddedNotificationRenderer::new_for_hmd(hw, hh, &config.overlay)
        } else {
            EmbeddedNotificationRenderer::new(&config.overlay)
        };
        let (notif, icon) = sample_notification();
        let (w, h) = renderer.dimensions();
        let rgba = renderer.render_notification(&notif, Some(&icon), SystemTime::now());

        overlay.submit_rgba8(w, h, rgba).map_err(|e| e.to_string())?;
        overlay.set_alpha(config.overlay.opacity).map_err(|e| e.to_string())?;
        overlay.show().map_err(|e| e.to_string())?;

        println!(
            "SteamVR overlay active ({w}x{h}, {:.2} m wide, curvature {:.2}, CAS {:.2}). Displaying sample card for 6 seconds...",
            config.overlay.physical_width_meters,
            config.overlay.curvature,
            config.overlay.sharpen_strength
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

fn run_daemon_headless(config: AppConfig, config_path: PathBuf) -> Result<(), String> {
    let presenter = HeadlessPresenter::new_connected();
    run_daemon_with_presenter(config, config_path, presenter)
}

fn run_daemon_steamvr(config: AppConfig, config_path: PathBuf) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let Some(_single_instance) = acquire_single_instance_guard()? else {
        println!("VR Notification System is already running.");
        return Ok(());
    };

    #[cfg(feature = "steamvr")]
    {
        let presenter = vr_notifications::vr::steamvr::SteamVrOverlay::new();
        run_daemon_with_presenter(config, config_path, presenter)
    }
    #[cfg(not(feature = "steamvr"))]
    {
        run_daemon_headless(config, config_path)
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
) -> Result<(), String> {
    let (tx, rx) = mpsc::sync_channel::<PlatformEvent>(256);
    let stop = install_shutdown_signal(tx.clone());
    let mut app = NotificationApp::new(config, presenter, Instant::now());
    app.set_config_path(config_path);
    if stop.load(Ordering::Acquire) {
        app.shutdown();
        println!("VR Notification System shut down cleanly.");
        return Ok(());
    }

    #[cfg(target_os = "windows")]
    let _listener = vr_notifications::platform::windows::WindowsNotificationListener::start(
        tx,
        app.cached_icon_apps_handle(),
        false,
    )
    .map_err(|e| e.to_string())?;

    #[cfg(not(target_os = "windows"))]
    {
        let _ = tx;
        return Err("OS notification listener is currently implemented for Windows only".to_owned());
    }

    if stop.load(Ordering::Acquire) {
        app.shutdown();
        println!("VR Notification System shut down cleanly.");
        return Ok(());
    }

    println!("VR Notification System running (event-driven, idle CPU <0.1%). Press Ctrl+C to exit.");
    app.run_event_loop(&rx, &stop);
    println!("VR Notification System shut down cleanly.");
    Ok(())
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
