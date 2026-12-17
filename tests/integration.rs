use std::collections::HashSet;
use std::time::{Duration, Instant, SystemTime};

use vr_notifications::app::NotificationApp;
use vr_notifications::config::{AppConfig, FilterMode, PrivacyMode};
use vr_notifications::notification::{AppIcon, Notification, NotificationId, PermissionState};
use vr_notifications::platform::PlatformEvent;
use vr_notifications::vr::HeadlessPresenter;

fn make_notif(id: u64, app_id: &str, app_name: &str, title: &str, body: &str) -> Notification {
    Notification {
        id: NotificationId(id),
        app_id: app_id.into(),
        app_name: app_name.into(),
        title: title.into(),
        body: body.into(),
        created_at: SystemTime::now(),
    }
}

fn encode_test_png(rgba: [u8; 4]) -> Vec<u8> {
    let mut img = image::RgbaImage::new(16, 16);
    for px in img.pixels_mut() {
        *px = image::Rgba(rgba);
    }
    let mut bytes = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut bytes);
    img.write_to(&mut cursor, image::ImageFormat::Png)
        .expect("encode png");
    bytes
}

#[test]
fn idle_and_static_display_perform_zero_extra_renders_and_uploads() {
    let now = Instant::now();
    let sys = SystemTime::now();
    let mut cfg = AppConfig::default();
    cfg.overlay.fade_in_ms = 100;
    cfg.overlay.fade_out_ms = 100;
    cfg.behavior.display_duration_ms = 5_000;

    let mut app = NotificationApp::new(cfg, HeadlessPresenter::new_connected(), now);

    // 1. Idle period: 10 simulated seconds -> 0 renders, 0 uploads.
    for sec in 1..=10 {
        app.tick(now + Duration::from_secs(sec), sys);
    }
    assert_eq!(app.render_stats().render_count, 0);
    assert_eq!(app.presenter().submit_count, 0);

    // 2. Notification arrives -> exactly 1 render and 1 texture upload.
    let t_arrive = now + Duration::from_secs(11);
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(1, "com.discord", "Discord", "Alex", "VR tonight?"),
            icon_bytes: Some(encode_test_png([88, 101, 242, 255])),
        },
        t_arrive,
        sys,
    );
    assert_eq!(app.render_stats().render_count, 1);
    assert_eq!(app.presenter().submit_count, 1);
    let expected_bytes = (app.config().overlay.width_px as usize)
        * (app.config().overlay.height_px as usize)
        * 4;
    assert_eq!(app.presenter().last_payload_bytes, expected_bytes);
    assert!(app.presenter().visible);

    // 3. Fade-in + static visible + fade-out -> alpha updates ONLY, ZERO additional renders/uploads!
    for step in 1..=250 {
        let t = t_arrive + Duration::from_millis(step * 20);
        app.tick(t, sys);
    }
    assert_eq!(
        app.render_stats().render_count,
        1,
        "fades and static display must never re-render pixels"
    );
    assert_eq!(
        app.presenter().submit_count,
        1,
        "fades and static display must never re-upload textures"
    );
    assert!(
        app.presenter().alpha_update_count >= 4,
        "opacity fade must drive SetOverlayAlpha"
    );
    assert!(!app.presenter().visible, "overlay must hide after expiration");
}

#[test]
fn steamvr_restart_automatically_recovers_active_overlay() {
    let now = Instant::now();
    let sys = SystemTime::now();
    let mut cfg = AppConfig::default();
    cfg.behavior.steamvr_health_check_ms = 1_000;
    cfg.behavior.display_duration_ms = 10_000;

    let mut app = NotificationApp::new(cfg, HeadlessPresenter::new_connected(), now);
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(10, "steam", "Steam", "Friend", "Joined game"),
            icon_bytes: None,
        },
        now,
        sys,
    );
    assert_eq!(app.presenter().submit_count, 1);

    // Simulate SteamVR exiting (VREvent_Quit).
    app.presenter_mut().simulate_quit = true;
    let t_quit = now + Duration::from_millis(1_100);
    app.tick(t_quit, sys);
    assert!(!app.presenter().connected);
    assert!(!app.presenter().visible);

    // Next health check reconnects and re-submits the still-active notification automatically.
    let t_reconnect = t_quit + Duration::from_millis(1_100);
    app.tick(t_reconnect, sys);
    assert!(app.presenter().connected);
    assert!(app.presenter().visible);
    assert_eq!(app.reconnect_count(), 1);
    assert_eq!(app.presenter().submit_count, 2);
}

#[test]
fn permission_revocation_degrades_gracefully_and_recovers() {
    let now = Instant::now();
    let sys = SystemTime::now();
    let mut app = NotificationApp::new(AppConfig::default(), HeadlessPresenter::new_connected(), now);

    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(1, "app", "App", "Hello", "World"),
            icon_bytes: None,
        },
        now,
        sys,
    );
    assert!(app.presenter().visible);

    // Revoke OS permission -> active & pending cleared, overlay hidden.
    app.handle_platform_event(
        PlatformEvent::PermissionChanged(PermissionState::Denied),
        now + Duration::from_millis(200),
        sys,
    );
    assert!(!app.presenter().visible);

    // Subsequent notifications are dropped while denied.
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(2, "app", "App", "Blocked", "While denied"),
            icon_bytes: None,
        },
        now + Duration::from_millis(400),
        sys,
    );
    assert!(!app.presenter().visible);
    assert_eq!(app.render_stats().render_count, 1);

    // Grant permission back -> notifications resume normally.
    app.handle_platform_event(
        PlatformEvent::PermissionChanged(PermissionState::Allowed),
        now + Duration::from_millis(600),
        sys,
    );
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(3, "app", "App", "Back", "Online"),
            icon_bytes: None,
        },
        now + Duration::from_millis(700),
        sys,
    );
    assert!(app.presenter().visible);
    assert_eq!(app.render_stats().render_count, 2);
}

#[test]
fn notification_flood_malformed_and_complex_unicode_stay_bounded() {
    let now = Instant::now();
    let sys = SystemTime::now();
    let mut cfg = AppConfig::default();
    cfg.behavior.max_pending = 16;
    cfg.behavior.max_cached_icons = 8;
    cfg.behavior.burst_max_per_app = 4;

    let mut app = NotificationApp::new(cfg, HeadlessPresenter::new_connected(), now);
    let png = encode_test_png([32, 160, 240, 255]);

    // Flood 200 distinct apps with huge malformed bodies, CJK, RTL, emoji, control chars, and icons.
    let huge_body = format!(
        "\0\x07\u{202E}こんにちはVR世界！مرحبا بالعالم 🚀👨‍👩‍👧‍👦 {}",
        "A".repeat(12_000)
    );
    for i in 1..=200u64 {
        let app_id = format!("com.flood.app{}", i % 40);
        app.handle_platform_event(
            PlatformEvent::NotificationArrived {
                notification: make_notif(
                    i,
                    &app_id,
                    &format!("App\0Name\n{i}"),
                    "Title\tWith\r\nControls 🔥",
                    &huge_body,
                ),
                icon_bytes: Some(png.clone()),
            },
            now + Duration::from_millis(i),
            sys,
        );
    }

    // Texture cache inside renderer must respect the bounded icon cap (8).
    assert!(app.render_stats().cached_textures <= 8);
    // Queue stats show burst & overflow bounds actively protected memory.
    let stats = app.queue_stats();
    assert!(stats.dropped_burst > 0 || stats.dropped_overflow > 0);
}

#[test]
fn allowlist_privacy_and_external_removal_reconciliation() {
    let now = Instant::now();
    let sys = SystemTime::now();
    let mut cfg = AppConfig::default();
    cfg.filter.mode = FilterMode::Allowlist;
    cfg.filter.allowlist = vec!["Discord".into()];
    cfg.behavior.privacy_mode = PrivacyMode::HideBody;

    let mut app = NotificationApp::new(cfg, HeadlessPresenter::new_connected(), now);

    // Non-allowlisted app dropped.
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(1, "other", "OtherApp", "Noise", "Ignored"),
            icon_bytes: None,
        },
        now,
        sys,
    );
    assert!(!app.presenter().visible);

    // Allowlisted app accepted with body masked.
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(2, "com.discord", "Discord", "Alex", "Super secret text"),
            icon_bytes: None,
        },
        now,
        sys,
    );
    assert!(app.presenter().visible);
    assert_eq!(app.render_stats().render_count, 1);

    // Reconcile with empty live ID set -> active notification removed externally, overlay hides.
    app.handle_platform_event(
        PlatformEvent::ReconciledLiveIds(HashSet::new()),
        now + Duration::from_millis(500),
        sys,
    );
    assert!(!app.presenter().visible);
}

#[test]
fn premultiplied_and_straight_alpha_corners_have_no_halos() {
    let mut straight_cfg = AppConfig::default().overlay;
    straight_cfg.premultiplied_alpha = false;
    straight_cfg.opacity = 0.90;

    let mut premul_cfg = straight_cfg.clone();
    premul_cfg.premultiplied_alpha = true;

    let mut r_straight = vr_notifications::ui::EmbeddedNotificationRenderer::new(&straight_cfg);
    let mut r_premul = vr_notifications::ui::EmbeddedNotificationRenderer::new(&premul_cfg);

    let icon_px = [200u8; 16 * 16 * 4];
    let icon = AppIcon::from_rgba8(16, 16, &icon_px, 1).unwrap();
    let notif = make_notif(1, "discord", "Discord", "Alex", "Transparent edge check");

    let s_bytes = r_straight.render_notification(&notif, Some(&icon), SystemTime::now());
    let p_bytes = r_premul.render_notification(&notif, Some(&icon), SystemTime::now());

    // Premultiplied pixels must satisfy R,G,B <= A everywhere (fundamental no-halo invariant).
    for px in p_bytes.as_chunks::<4>().0 {
        assert!(
            px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3],
            "premultiplied channel exceeded alpha: {px:?}"
        );
    }

    // Straight-alpha rounded-corner AA pixels (0 < A < base_alpha) must carry un-darkened
    // card/border RGB (no black halo bleeding into edge colors).
    let base_a = (straight_cfg.opacity * 255.0 + 0.5) as u8;
    let mut aa_pixels = 0usize;
    for px in s_bytes.as_chunks::<4>().0 {
        if px[3] > 0 && px[3] < base_a {
            aa_pixels += 1;
            assert!(
                px[0] > 0 || px[1] > 0 || px[2] > 0,
                "straight-alpha edge pixel had black RGB halo: {px:?}"
            );
        }
    }
    assert!(aa_pixels > 0, "expected anti-aliased rounded-corner pixels");

    // Transparent margin pixels in both modes must be exact [0, 0, 0, 0].
    for x in 0..1024 {
        let off = x * 4;
        assert_eq!(&s_bytes[off..off + 4], &[0, 0, 0, 0]);
        assert_eq!(&p_bytes[off..off + 4], &[0, 0, 0, 0]);
    }
}

#[test]
fn renderer_handles_all_boundary_resolutions_and_radii_without_panic() {
    let notif = make_notif(1, "discord", "Discord", "Alex", "Boundary resolution check");
    for (w, h, r) in [
        (256, 96, 0.0),
        (256, 1024, 128.0),
        (512, 512, 24.0),
        (2048, 1024, 512.0),
    ] {
        let mut cfg = AppConfig::default().overlay;
        cfg.width_px = w;
        cfg.height_px = h;
        cfg.corner_radius_px = r;
        let mut renderer = vr_notifications::ui::EmbeddedNotificationRenderer::new(&cfg);
        let bytes = renderer.render_notification(&notif, None, SystemTime::now());
        assert_eq!(bytes.len(), (w as usize) * (h as usize) * 4);
    }
}

#[test]
fn expired_active_preserves_fifo_order_and_blocked_apps_do_not_evict_icons() {
    let now = Instant::now();
    let sys = SystemTime::now();
    let mut cfg = AppConfig::default();
    cfg.behavior.display_duration_ms = 1_000;
    cfg.behavior.max_cached_icons = 1;
    cfg.filter.blocklist = vec!["blocked.app".into()];

    let mut app = NotificationApp::new(cfg, HeadlessPresenter::new_connected(), now);
    let png = encode_test_png([50, 120, 220, 255]);

    // 1. N1 activates and caches allowed app icon.
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(1, "allowed.app", "Allowed", "First", "Msg 1"),
            icon_bytes: Some(png.clone()),
        },
        now,
        sys,
    );
    assert_eq!(app.render_stats().cached_textures, 1);

    // 2. Blocked app arrives with an icon -> must NOT decode or evict allowed.app's icon!
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(2, "blocked.app", "Blocked", "Spam", "Drop me"),
            icon_bytes: Some(png),
        },
        now + Duration::from_millis(100),
        sys,
    );
    assert_eq!(app.render_stats().cached_textures, 1);

    // 3. N3 queues behind N1.
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(3, "allowed.app", "Allowed", "Second", "Msg 2"),
            icon_bytes: None,
        },
        now + Duration::from_millis(200),
        sys,
    );

    // 4. N1 expires before tick(); N4 arrives -> N3 (queued earlier) must activate before N4!
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(4, "allowed.app", "Allowed", "Third", "Msg 3"),
            icon_bytes: None,
        },
        now + Duration::from_millis(1_500),
        sys,
    );
    assert_eq!(app.render_stats().render_count, 2);
    assert_eq!(
        app.active_notification_id(),
        Some(NotificationId(3)),
        "FIFO order violated: pending N3 must activate before newly arrived N4"
    );

    // 5. After N3 expires, N4 must be promoted next.
    app.tick(now + Duration::from_millis(2_600), sys);
    assert_eq!(app.active_notification_id(), Some(NotificationId(4)));
    assert_eq!(app.render_stats().render_count, 3);
}

#[test]
fn auto_match_hmd_ppd_resizes_renderer_on_connect() {
    let now = Instant::now();
    let sys = SystemTime::now();
    let mut cfg = AppConfig::default();
    cfg.overlay.auto_match_hmd_ppd = true;

    let mut presenter = HeadlessPresenter::new_connected();
    presenter.simulated_hmd_resolution = Some((648, 204));

    let mut app = NotificationApp::new(cfg, presenter, now);
    assert_eq!(app.renderer().dimensions(), (648, 204));

    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(1, "discord", "Discord", "Alex", "Sharp HMD matched text"),
            icon_bytes: None,
        },
        now,
        sys,
    );
    assert_eq!(app.presenter().last_dimensions, (648, 204));
    assert_eq!(app.presenter().last_payload_bytes, 648 * 204 * 4);

    // Simulate SteamVR restart with a different HMD resolution -> reconnect must resize cleanly.
    app.presenter_mut().simulate_quit = true;
    app.presenter_mut().simulated_hmd_resolution = Some((768, 240));
    let t_quit = now + Duration::from_secs(3);
    app.tick(t_quit, sys);
    assert!(!app.presenter().connected);

    let t_reconnect = t_quit + Duration::from_secs(3);
    app.tick(t_reconnect, sys);
    assert!(app.presenter().connected);
    assert_eq!(app.renderer().dimensions(), (768, 240));
}
