use std::collections::HashSet;
use std::time::{Duration, Instant, SystemTime};

use vr_notifications::app::NotificationApp;
use vr_notifications::config::{AppConfig, FilterMode, PrivacyMode};
use vr_notifications::notification::{AppIcon, Notification, NotificationId, PermissionState};
use vr_notifications::platform::{NotificationImage, PlatformEvent};
use vr_notifications::ui::PersistenceStatus;
use vr_notifications::vr::{DashboardEvent, HeadlessPresenter};

fn make_notif(id: u64, app_id: &str, app_name: &str, title: &str, body: &str) -> Notification {
    Notification {
        id: NotificationId(id),
        app_id: app_id.into(),
        app_name: app_name.into(),
        title: title.into(),
        body: body.into(),
        created_at: SystemTime::now(),
        icon_key: None,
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
    cfg.overlay.entry_animation = vr_notifications::config::TransitionStyle::Pop;
    cfg.overlay.exit_animation = vr_notifications::config::TransitionStyle::Pop;
    cfg.overlay.queued_transition = vr_notifications::config::TransitionStyle::Fade;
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
            icon: Some(NotificationImage::app_logo(encode_test_png([88, 101, 242, 255]))),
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

    // 3. Pop-in + static visible + pop-out -> alpha + overlay width updates ONLY,
    //    ZERO additional renders/uploads!
    let mut saw_overshoot = false;
    let mut saw_settled = false;
    let mut saw_shrink = false;
    for step in 1..=250 {
        let t = t_arrive + Duration::from_millis(step * 20);
        app.tick(t, sys);
        let s = app.presenter().current_width_scale;
        if step <= 5 && s > 1.03 {
            saw_overshoot = true;
        }
        if step == 50 && (s - 1.0).abs() < 0.001 {
            saw_settled = true;
        }
        if (246..250).contains(&step) && s < 0.90 {
            saw_shrink = true;
        }
    }
    assert_eq!(
        app.render_stats().render_count,
        1,
        "pop/fade animations and static display must never re-render pixels"
    );
    assert_eq!(
        app.presenter().submit_count,
        1,
        "pop/fade animations and static display must never re-upload textures"
    );
    assert!(
        app.presenter().alpha_update_count >= 4,
        "opacity fade must drive SetOverlayAlpha"
    );
    assert!(
        app.presenter().scale_update_count >= 4,
        "pop animation must drive SetOverlayWidthInMeters"
    );
    assert!(saw_overshoot, "expected ~1.05x pop-in overshoot");
    assert!(saw_settled, "expected card to settle cleanly at 1.0x");
    assert!(saw_shrink, "expected card to shrink during pop-out");
    assert!(
        (app.presenter().current_width_scale - 1.0).abs() < 0.001,
        "overlay width scale must reset to 1.0x after hide"
    );
    assert!(!app.presenter().visible, "overlay must hide after expiration");

    // 4. Default config (Fade in, Pop out, Fade queued) performs Fade on entry and Pop on exit,
    //    and queued promotion stays Fade (zero overshoot on the second queued notification).
    let mut cfg_def = AppConfig::default();
    cfg_def.overlay.fade_in_ms = 100;
    cfg_def.overlay.fade_out_ms = 100;
    cfg_def.behavior.display_duration_ms = 1_000;
    let mut app_def = NotificationApp::new(cfg_def, HeadlessPresenter::new_connected(), now);
    app_def.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(2, "com.discord", "Discord", "Alex", "First"),
            icon: None,
        },
        now,
        sys,
    );
    app_def.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(3, "com.discord", "Discord", "Alex", "Second queued"),
            icon: None,
        },
        now + Duration::from_millis(10),
        sys,
    );
    // Entry is Fade -> width scale stays 1.0 throughout entry.
    for step in 1..=6 {
        app_def.tick(now + Duration::from_millis(step * 20), sys);
        assert!(
            (app_def.presenter().current_width_scale - 1.0).abs() < 0.001,
            "default entry should be Fade (scale 1.0)"
        );
    }
    // Advance past first expiration to promote queued card and run its entry (also Fade: scale 1.0).
    for step in 45..=58 {
        app_def.tick(now + Duration::from_millis(step * 20), sys);
        if step >= 51 {
            assert!(
                (app_def.presenter().current_width_scale - 1.0).abs() < 0.001,
                "queued promotion should stay Fade (scale 1.0) at step {step}"
            );
        }
    }
    assert!(app_def.presenter().visible, "queued notification should be active");
    assert_eq!(app_def.render_stats().render_count, 2);
}

#[test]
fn animation_tab_preview_plays_full_cycle_and_restores_static_preview() {
    let now = Instant::now();
    let sys = SystemTime::now();
    let mut cfg = AppConfig::default();
    cfg.overlay.entry_animation = vr_notifications::config::TransitionStyle::Pop;
    cfg.overlay.exit_animation = vr_notifications::config::TransitionStyle::Pop;
    cfg.overlay.fade_in_ms = 100;
    cfg.overlay.fade_out_ms = 100;
    cfg.behavior.display_duration_ms = 1_000;

    let mut app = NotificationApp::new(cfg, HeadlessPresenter::new_connected(), now);
    app.presenter_mut().dashboard_visible = true;
    app.presenter_mut().dashboard_tab_active = true;
    app.tick(now + Duration::from_secs(3), sys);

    // Switch to Animation tab (x=624..828, y=92..138) and click Play Full Preview (x=312..652, y=554..602).
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 700.0, y: 115.0 });
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 450.0, y: 575.0 });
    let t0 = now + Duration::from_millis(3_050);
    app.tick(t0, sys);
    assert!(app.dashboard_state().animation_preview_playing);
    let renders_before = app.render_stats().render_count;
    let submits_before = app.presenter().submit_count;

    // Drive full In -> Hold -> Out cycle: zero extra CPU renders / texture uploads.
    let mut saw_pop = false;
    for step in 1..=60 {
        app.tick(t0 + Duration::from_millis(step * 20), sys);
        if step <= 5 && app.presenter().current_width_scale > 1.02 {
            saw_pop = true;
        }
    }
    assert!(saw_pop, "Animation tab preview must run staged Pop entry");
    assert_eq!(app.render_stats().render_count, renders_before);
    assert_eq!(app.presenter().submit_count, submits_before);
    assert!(
        !app.dashboard_state().animation_preview_playing,
        "preview must reset button state after full cycle completes"
    );
    assert!((app.presenter().current_width_scale - 1.0).abs() < 0.001);
    assert!(app.presenter().visible, "static preview card should return");

    // Toggling footer Preview: OFF while animation preview plays cancels preview & hides card.
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 450.0, y: 575.0 });
    let t1 = t0 + Duration::from_millis(1_300);
    app.tick(t1, sys);
    assert!(app.dashboard_state().animation_preview_playing);
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 100.0, y: 660.0 });
    app.tick(t1 + Duration::from_millis(20), sys);
    assert!(!app.dashboard_state().animation_preview_playing);
    assert!(!app.presenter().visible);

    // Real notification arriving mid-preview cancels preview cleanly and queues dashboard refresh.
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 450.0, y: 575.0 });
    let t2 = t1 + Duration::from_millis(100);
    app.tick(t2, sys);
    assert!(app.dashboard_state().animation_preview_playing);
    let dash_submits_before = app.presenter().dashboard_submit_count;
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(99, "com.discord", "Discord", "Alex", "Real alert"),
            icon: None,
        },
        t2 + Duration::from_millis(20),
        sys,
    );
    assert!(!app.dashboard_state().animation_preview_playing);
    // Advance past MIN_DASHBOARD_RAW_SUBMIT_INTERVAL (33 ms) so the queued refresh flushes.
    app.tick(t2 + Duration::from_millis(60), sys);
    assert!(
        app.presenter().dashboard_submit_count > dash_submits_before,
        "Animation tab must refresh button label after real notification cancels preview"
    );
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
            icon: None,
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
            icon: None,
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
            icon: None,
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
            icon: None,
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
                icon: Some(NotificationImage::app_logo(png.clone())),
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
    cfg.filter.allowlist = vec!["com.discord".into()];
    cfg.behavior.privacy_mode = PrivacyMode::HideBody;

    let mut app = NotificationApp::new(cfg, HeadlessPresenter::new_connected(), now);

    // Non-allowlisted app (and spoofed display name) dropped.
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(1, "other", "OtherApp", "Noise", "Ignored"),
            icon: None,
        },
        now,
        sys,
    );
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(9, "com.evil.phish", "Discord", "Fake", "Spoofed"),
            icon: None,
        },
        now,
        sys,
    );
    assert!(!app.presenter().visible);

    // Allowlisted app accepted with body masked.
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(2, "com.discord", "Discord", "Alex", "Super secret text"),
            icon: None,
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

    // Far transparent margin pixels (y = 0, card_t >= 2) in both modes must be exact [0, 0, 0, 0].
    for x in 0..1024 {
        let off = x * 4;
        assert_eq!(&s_bytes[off..off + 4], &[0, 0, 0, 0]);
        assert_eq!(&p_bytes[off..off + 4], &[0, 0, 0, 0]);
    }
    // Straight-alpha 1 px halo immediately outside every alpha > 0 card pixel (including
    // rounded-corner tangent junctions) must carry non-black border RGB with alpha == 0.
    let card_t = 4usize;
    let card_l = 4usize;
    let card_r = 1020usize;
    for x in card_l..card_r {
        if s_bytes[(card_t * 1024 + x) * 4 + 3] > 0 {
            let h_off = ((card_t - 1) * 1024 + x) * 4;
            assert_eq!(s_bytes[h_off + 3], 0);
            assert!(
                s_bytes[h_off] > 0 && s_bytes[h_off + 2] > 0,
                "straight-alpha top bleed missing at tangent/edge x={x}: {:?}",
                &s_bytes[h_off..h_off + 4]
            );
            let p_off = h_off;
            assert_eq!(&p_bytes[p_off..p_off + 4], &[0, 0, 0, 0]);
        }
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
            icon: Some(NotificationImage::app_logo(png.clone())),
        },
        now,
        sys,
    );
    assert_eq!(app.render_stats().cached_textures, 1);

    // 2. Blocked app arrives with an icon -> must NOT decode or evict allowed.app's icon!
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(2, "blocked.app", "Blocked", "Spam", "Drop me"),
            icon: Some(NotificationImage::app_logo(png)),
        },
        now + Duration::from_millis(100),
        sys,
    );
    assert_eq!(app.render_stats().cached_textures, 1);

    // 3. N3 queues behind N1.
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(3, "allowed.app", "Allowed", "Second", "Msg 2"),
            icon: None,
        },
        now + Duration::from_millis(200),
        sys,
    );

    // 4. N1 expires before tick(); N4 arrives -> N3 (queued earlier) must activate before N4!
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(4, "allowed.app", "Allowed", "Third", "Msg 3"),
            icon: None,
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
            icon: None,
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

#[test]
fn per_notification_custom_images_do_not_clobber_same_app_and_respect_privacy() {
    let now = Instant::now();
    let sys = SystemTime::now();
    let mut cfg = AppConfig::default();
    cfg.behavior.display_duration_ms = 1_000;

    let mut app = NotificationApp::new(cfg, HeadlessPresenter::new_connected(), now);
    let alex_pfp = encode_test_png([235, 64, 52, 255]); // red avatar
    let bob_pfp = encode_test_png([52, 220, 110, 255]); // green avatar

    // Two Discord messages arrive back-to-back with distinct per-notification PFPs.
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(1, "com.discord", "Discord", "Alex", "First message"),
            icon: Some(NotificationImage::custom("img:alex".into(), alex_pfp, true)),
        },
        now,
        sys,
    );
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(2, "com.discord", "Discord", "Bob", "Second message"),
            icon: Some(NotificationImage::custom("img:bob".into(), bob_pfp, true)),
        },
        now + Duration::from_millis(50),
        sys,
    );

    // Center of enlarged icon box while Alex is active must be strongly red (R >> G).
    let layout = vr_notifications::ui::CardLayout::compute(1024, 320, 26.0, 1.0);
    let cx = (layout.icon_image.x + layout.icon_image.w / 2) as usize;
    let cy = (layout.icon_image.y + layout.icon_image.h / 2) as usize;
    let center_off = (cy * 1024 + cx) * 4;
    let alex_rgba = app.renderer().rgba_bytes();
    assert!(
        alex_rgba[center_off] > 180 && alex_rgba[center_off + 1] < 100,
        "expected red Alex avatar at icon center, got {:?}",
        &alex_rgba[center_off..center_off + 4]
    );

    // Advance past Alex's expiration -> Bob promotes and must render Bob's green avatar (G >> R).
    app.tick(now + Duration::from_millis(1_100), sys);
    assert_eq!(app.active_notification_id(), Some(NotificationId(2)));
    let bob_rgba = app.renderer().rgba_bytes();
    assert!(
        bob_rgba[center_off + 1] > 170 && bob_rgba[center_off] < 100,
        "expected green Bob avatar at icon center, got {:?}",
        &bob_rgba[center_off..center_off + 4]
    );

    // Under HideTitleAndBody privacy mode, a new sender's custom PFP must be suppressed (not cached).
    app.filter_mut().set_privacy_mode(PrivacyMode::HideTitleAndBody);
    let cached_before = app.render_stats().cached_textures;
    let carol_pfp = encode_test_png([40, 120, 250, 255]);
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(3, "com.discord", "Discord", "Carol", "Private DM"),
            icon: Some(NotificationImage::custom("img:carol".into(), carol_pfp, true)),
        },
        now + Duration::from_millis(2_500),
        sys,
    );
    assert_eq!(app.active_notification_id(), Some(NotificationId(3)));
    assert_eq!(
        app.render_stats().cached_textures,
        cached_before,
        "HideTitleAndBody must not cache or display per-notification custom PFPs"
    );
}

#[test]
fn dashboard_settings_reactive_lazy_ram_and_explicit_apply_save_revert() {
    let now = Instant::now();
    let sys = SystemTime::now();
    let dir = std::env::temp_dir().join(format!("vr-notif-dash-test-{}", std::process::id()));
    let cfg_path = dir.join("vr-notifications.ron");
    let _ = std::fs::remove_dir_all(&dir);

    let cfg = AppConfig::default().validated();
    let mut app = NotificationApp::new(cfg.clone(), HeadlessPresenter::new_connected(), now);
    app.set_config_path(cfg_path.clone());

    // 1. Closed: 0 B dashboard renderer allocated, zero clears/submits.
    assert!(!app.dashboard_renderer_allocated());
    assert_eq!(app.presenter().dashboard_submit_count, 0);
    assert_eq!(app.dashboard_status(), PersistenceStatus::Saved);

    // 2. Open SteamVR dashboard + click our tab -> lazy-allocates renderer & shows preview card
    //    without touching NotificationQueue stats.
    app.presenter_mut().dashboard_visible = true;
    app.presenter_mut().dashboard_tab_active = true;
    let t_open = now + Duration::from_secs(3);
    app.tick(t_open, sys);

    assert!(app.dashboard_renderer_allocated());
    assert!(app.presenter().visible_in_dashboard);
    assert!(app.presenter().visible);
    assert_eq!(app.presenter().dashboard_submit_count, 1);
    assert_eq!(app.queue_stats().accepted, 0);

    // 3. Staring at the open tab with zero pointer events performs ZERO extra renders/uploads!
    for step in 1..=10 {
        app.tick(t_open + Duration::from_millis(step * 20), sys);
    }
    assert_eq!(app.presenter().dashboard_submit_count, 1);
    assert_eq!(app.render_stats().render_count, 1);

    // 4. Drag Distance slider -> live preview updates, ACTIVE config unchanged, ZERO disk writes,
    //    status unmistakably reports UnappliedAndUnsaved.
    let dist_y = 164.0 + 2.0 * 64.0 + 24.0;
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 650.0, y: dist_y });
    let t_drag = t_open + Duration::from_millis(240);
    app.tick(t_drag, sys);

    assert_eq!(app.dashboard_status(), PersistenceStatus::UnappliedAndUnsaved);
    assert_eq!(
        app.config().overlay.position_meters[2],
        cfg.overlay.position_meters[2],
        "dragging slider must not mutate active config before Apply/Save"
    );
    let preview_z = app
        .presenter()
        .last_configured_overlay
        .as_ref()
        .unwrap()
        .position_meters[2];
    assert!(preview_z < -1.5, "preview overlay should move farther away, got {preview_z}");
    assert!(!cfg_path.exists(), "dragging sliders must never write to disk");

    // 5. Switch away from tab without Apply/Save -> ZERO disk writes, dashboard renderer freed,
    //    compositor texture cleared, preview hidden, real overlay reverted back to active config!
    app.presenter_mut().dashboard_tab_active = false;
    let t_leave = t_drag + Duration::from_millis(20);
    app.tick(t_leave, sys);

    assert!(!app.dashboard_renderer_allocated());
    assert_eq!(app.render_stats().cached_textures, 0, "preview icon texture must be evicted on leave");
    assert_eq!(app.presenter().dashboard_clear_count, 1);
    assert!(!app.presenter().visible_in_dashboard);
    assert!(!app.presenter().visible);
    assert_eq!(
        app.presenter()
            .last_configured_overlay
            .as_ref()
            .unwrap()
            .position_meters[2],
        cfg.overlay.position_meters[2],
        "leaving without Apply must revert live overlay back to active config"
    );
    assert!(!cfg_path.exists(), "leaving tab must never auto-save to disk");

    // 6. Reopen tab -> staged draft is still preserved with UnappliedAndUnsaved status!
    app.presenter_mut().dashboard_tab_active = true;
    let t_reopen = t_leave + Duration::from_millis(600);
    app.tick(t_reopen, sys);
    assert!(app.dashboard_renderer_allocated());
    assert_eq!(app.dashboard_status(), PersistenceStatus::UnappliedAndUnsaved);

    // 7. Click Apply (x=788, y=660) -> updates active config in memory, ZERO disk writes,
    //    status becomes AppliedNotSaved.
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 788.0, y: 660.0 });
    let t_apply = t_reopen + Duration::from_millis(20);
    app.tick(t_apply, sys);
    assert_eq!(app.dashboard_status(), PersistenceStatus::AppliedNotSaved);
    assert_eq!(app.config().overlay.position_meters[2], preview_z);
    assert!(!cfg_path.exists(), "Apply must not write to disk");

    // 8. Click Save (x=920, y=660) -> atomic write to disk succeeds, status becomes Saved.
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 920.0, y: 660.0 });
    let t_save = t_apply + Duration::from_millis(20);
    app.tick(t_save, sys);
    assert_eq!(app.dashboard_status(), PersistenceStatus::Saved);
    assert!(cfg_path.exists());
    let reloaded = AppConfig::load_or_default(&cfg_path).expect("reload saved RON");
    assert_eq!(reloaded.overlay.position_meters[2], preview_z);

    // 9. Modify again and click Revert (x=512, y=660) -> restores staged to saved.
    let renders_before_drag = app.render_stats().render_count;
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 340.0, y: dist_y });
    app.tick(t_save + Duration::from_millis(20), sys);
    assert_eq!(app.dashboard_status(), PersistenceStatus::UnappliedAndUnsaved);
    assert_eq!(
        app.render_stats().render_count,
        renders_before_drag,
        "non-visual Distance drag before release must not re-render notification card"
    );
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 512.0, y: 660.0 });
    app.tick(t_save + Duration::from_millis(40), sys);
    assert_eq!(app.dashboard_status(), PersistenceStatus::Saved);
    assert_eq!(app.dashboard_state().staged.overlay.position_meters[2], preview_z);

    // 10. Real notification arriving while preview is visible takes precedence cleanly.
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(99, "com.discord", "Discord", "Live", "Arrived during preview"),
            icon: None,
        },
        t_save + Duration::from_millis(60),
        sys,
    );
    assert_eq!(app.active_notification_id(), Some(NotificationId(99)));

    // 11. Stale Hidden queued while tab closed is discarded on reopen (renderer stays active).
    app.presenter_mut().dashboard_tab_active = false;
    app.tick(t_save + Duration::from_millis(80), sys);
    assert!(!app.dashboard_renderer_allocated());
    app.presenter_mut().dashboard_events.push(DashboardEvent::Hidden);
    app.presenter_mut().dashboard_tab_active = true;
    app.tick(t_save + Duration::from_millis(600), sys);
    assert!(app.dashboard_renderer_allocated());

    // 12. Same-batch Save + Hidden commits Save before leaving the tab.
    let t_batch = t_save + Duration::from_millis(620);
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 400.0, y: dist_y });
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 920.0, y: 660.0 });
    app.presenter_mut().dashboard_events.push(DashboardEvent::Hidden);
    app.tick(t_batch, sys);
    assert!(!app.dashboard_renderer_allocated());
    assert_eq!(app.dashboard_status(), PersistenceStatus::Saved);
    let after_batch = AppConfig::load_or_default(&cfg_path).expect("reload after Save+Hidden");
    assert_eq!(after_batch.overlay.position_meters[2], app.config().overlay.position_meters[2]);

    // 13. Same-batch [Save, Revert] must commit the staged edit BEFORE reverting (arrival order).
    app.presenter_mut().dashboard_tab_active = true;
    app.tick(t_batch + Duration::from_millis(600), sys);
    let expected_z = app.config().overlay.position_meters[2];
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 700.0, y: dist_y });
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 920.0, y: 660.0 });
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 512.0, y: 660.0 });
    app.tick(t_batch + Duration::from_millis(620), sys);
    let saved_after_save_then_revert =
        AppConfig::load_or_default(&cfg_path).expect("reload after Save+Revert");
    assert!(
        saved_after_save_then_revert.overlay.position_meters[2] < expected_z - 0.1,
        "Save followed by Revert in same batch must preserve the saved edit"
    );

    // 14. Save failure (directory path) surfaces SaveFailed accurately.
    app.set_config_path(dir.clone());
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 920.0, y: 660.0 });
    app.tick(t_batch + Duration::from_millis(640), sys);
    assert_eq!(app.dashboard_status(), PersistenceStatus::SaveFailed);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dashboard_pose_drag_triggers_zero_notification_rerenders_and_restart_reverts_dirty_renderer() {
    let now = Instant::now();
    let sys = SystemTime::now();
    let cfg = AppConfig::default().validated();
    let mut app = NotificationApp::new(cfg.clone(), HeadlessPresenter::new_connected(), now);
    app.presenter_mut().simulated_hmd_resolution = Some((648, 204));
    app.presenter_mut().dashboard_visible = true;
    app.presenter_mut().dashboard_tab_active = true;

    let t0 = now + Duration::from_secs(3);
    app.tick(t0, sys);
    let notif_renders_after_open = app.render_stats().render_count;

    // Drag X, Y, Pitch, Yaw -> ZERO notification card re-renders!
    for row in [0u32, 1, 3, 4] {
        let y = 164.0 + row as f32 * 64.0 + 24.0;
        app.presenter_mut()
            .dashboard_events
            .push(DashboardEvent::PointerDown { x: 420.0, y });
        app.tick(t0 + Duration::from_millis(20 * (row as u64 + 1)), sys);
    }
    assert_eq!(
        app.render_stats().render_count,
        notif_renders_after_open,
        "pose slider drags must never re-render the notification card"
    );

    // Edit Text Scale (visual slider on Appearance tab) without Apply, then simulate SteamVR quit.
    let t_tab = t0 + Duration::from_millis(120);
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 400.0, y: 112.0 });
    app.tick(t_tab, sys);
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 750.0, y: 188.0 });
    app.tick(t_tab + Duration::from_millis(20), sys);
    assert_eq!(app.dashboard_status(), PersistenceStatus::UnappliedAndUnsaved);

    app.presenter_mut().simulate_quit = true;
    app.tick(t_tab + Duration::from_secs(3), sys);
    assert!(!app.dashboard_renderer_allocated());
    assert_eq!(app.config().overlay.text_scale, cfg.overlay.text_scale);

    // Reconnect SteamVR at the same HMD resolution and ensure rendering succeeds cleanly.
    app.tick(t_tab + Duration::from_secs(6), sys);
    assert!(app.presenter().connected);
    assert_eq!(app.renderer().dimensions(), (648, 204));
}

#[test]
fn autostart_defaults_on_respects_steamvr_and_drag_submit_throttles() {
    use vr_notifications::vr::DashboardEvent;

    let now = Instant::now();
    let sys = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let cfg = AppConfig::default().validated();
    assert!(cfg.behavior.autostart_with_steamvr, "autostart must default ON");

    let mut app = NotificationApp::new(cfg, HeadlessPresenter::new_connected(), now);
    assert!(app.presenter().autostart_registered);
    assert_eq!(app.presenter().autostart_enabled, Some(true));
    assert_eq!(app.presenter().autostart_set_count, 0);

    // Simulate user turning off auto-launch inside SteamVR's own menu, then reconnect.
    app.presenter_mut().autostart_enabled = Some(false);
    app.presenter_mut().simulate_quit = true;
    app.tick(now + Duration::from_secs(3), sys);
    app.tick(now + Duration::from_secs(6), sys);
    assert_eq!(
        app.presenter().autostart_enabled,
        Some(false),
        "reconnect must respect SteamVR-side auto-launch choice when already registered"
    );

    // Open dashboard tab and verify zero duplicate submits when idle.
    app.presenter_mut().dashboard_visible = true;
    app.presenter_mut().dashboard_tab_active = true;
    let t_open = now + Duration::from_secs(8);
    app.tick(t_open, sys);
    assert_eq!(app.presenter().dashboard_submit_count, 1);
    app.tick(t_open + Duration::from_millis(10), sys);
    assert_eq!(app.presenter().dashboard_submit_count, 1);

    // Rapid slider drag inside <33 ms window (t_open+16, t_open+32) coalesces SetOverlayRaw uploads
    // and flushes on the 33 ms (~30 Hz) timer deadline even while still held, then again on release.
    let dist_y = 164.0 + 2.0 * 64.0 + 24.0;
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 600.0, y: dist_y });
    let t_d0 = t_open + Duration::from_millis(16);
    app.tick(t_d0, sys);
    assert_eq!(app.presenter().dashboard_submit_count, 1, "drag immediately after open is throttled");
    assert!(app.next_wait_duration(t_d0) <= Duration::from_millis(17));

    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerMove { x: 700.0, y: dist_y });
    app.tick(t_d0 + Duration::from_millis(16), sys);
    assert_eq!(app.presenter().dashboard_submit_count, 1, "continuous drag must stay throttled at ~30 Hz");

    // Held drag flushes automatically once the 33 ms deadline arrives (no PointerUp yet).
    app.tick(t_open + Duration::from_millis(34), sys);
    assert_eq!(app.presenter().dashboard_submit_count, 2, "33 ms deadline must flush still-held drag");

    // Another drag inside the next 33 ms window flushes immediately on PointerUp.
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerMove { x: 640.0, y: dist_y });
    app.tick(t_open + Duration::from_millis(50), sys);
    assert_eq!(app.presenter().dashboard_submit_count, 2);
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerUp { x: 640.0, y: dist_y });
    app.tick(t_open + Duration::from_millis(66), sys);
    assert_eq!(app.presenter().dashboard_submit_count, 3, "PointerUp must flush immediately");

    // Toggle Autostart in Appearance tab (4th column: x=608..788, y=500..552).
    // Note: reconnect synced SteamVR's external `false` back into config & UI automatically!
    let t_tab = t_open + Duration::from_millis(140);
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 400.0, y: 112.0 });
    app.tick(t_tab, sys);
    assert!(
        !app.dashboard_state().staged.behavior.autostart_with_steamvr,
        "UI must reflect SteamVR's external autostart=false state on reconnect"
    );
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 690.0, y: 526.0 });
    app.tick(t_tab + Duration::from_millis(20), sys);
    assert!(app.dashboard_state().staged.behavior.autostart_with_steamvr);
    assert_eq!(app.presenter().autostart_set_count, 0, "staged toggle must not apply before Apply/Save");

    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 788.0, y: 660.0 });
    app.tick(t_tab + Duration::from_millis(40), sys);
    assert!(app.config().behavior.autostart_with_steamvr);
    assert_eq!(app.presenter().autostart_enabled, Some(true));
    assert_eq!(app.presenter().autostart_set_count, 1);

    // Toggling back OFF + Apply disables SteamVR autostart cleanly in one cycle.
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 690.0, y: 526.0 });
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 788.0, y: 660.0 });
    app.tick(t_tab + Duration::from_millis(60), sys);
    assert!(!app.config().behavior.autostart_with_steamvr);
    assert_eq!(app.presenter().autostart_enabled, Some(false));
    assert_eq!(app.presenter().autostart_set_count, 2);

    // Face Eyes auto-tracks X/Y/Distance and manual Pitch override disables it cleanly.
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 100.0, y: 112.0 });
    app.tick(t_tab + Duration::from_millis(80), sys);
    assert!(app.dashboard_state().staged.overlay.face_viewer);
    // Click Bottom-Right preset (x=800..980, y=556..602).
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 890.0, y: 579.0 });
    app.tick(t_tab + Duration::from_millis(100), sys);
    assert_eq!(app.dashboard_state().staged.overlay.pitch_deg, -20.0);
    assert_eq!(app.dashboard_state().staged.overlay.yaw_deg, -21.0);
    // Manual Pitch drag (row 3: y=164+3*64+24=380) disables face_viewer.
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 700.0, y: 380.0 });
    app.tick(t_tab + Duration::from_millis(120), sys);
    assert!(!app.dashboard_state().staged.overlay.face_viewer);
}

#[test]
fn dashboard_hover_emits_zero_uploads_and_disconnect_avoids_busy_spin() {
    use vr_notifications::vr::DashboardEvent;

    let now = Instant::now();
    let sys = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let mut app = NotificationApp::new(AppConfig::default(), HeadlessPresenter::new_connected(), now);

    app.presenter_mut().dashboard_visible = true;
    app.presenter_mut().dashboard_tab_active = true;
    let t0 = now + Duration::from_secs(2);
    app.tick(t0, sys);
    assert_eq!(app.presenter().dashboard_submit_count, 1);

    // Sweeping pointer over buttons and sliders without dragging must trigger ZERO SetOverlayRaw uploads.
    let t1 = t0 + Duration::from_millis(16);
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerMove { x: 788.0, y: 660.0 }); // Apply button
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerMove { x: 920.0, y: 660.0 }); // Save button
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerLeave);
    app.tick(t1, sys);
    assert_eq!(
        app.presenter().dashboard_submit_count,
        1,
        "hovering without dragging must not trigger SetOverlayRaw flicker"
    );

    // Silent presenter disconnect while a throttled drag submit is pending must clean up
    // on the next tick and NOT busy-spin.
    let dist_y = 164.0 + 2.0 * 64.0 + 24.0;
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 600.0, y: dist_y });
    let t2 = t1 + Duration::from_millis(16);
    app.tick(t2, sys);
    assert_eq!(app.presenter().dashboard_submit_count, 1);
    app.presenter_mut().connected = false;
    let t3 = t2 + Duration::from_millis(60);
    app.tick(t3, sys);
    assert!(!app.dashboard_renderer_allocated());
    let disconnected_wait = app.next_wait_duration(t3);
    assert!(
        disconnected_wait > Duration::ZERO,
        "disconnected presenter must not busy-spin on queued dashboard submit, got {disconnected_wait:?}"
    );
}

#[test]
fn raw_bgra8_app_logo_adopts_zero_copy_and_masks_corners() {
    let t0 = Instant::now();
    let cfg = AppConfig::default();
    let mut app = NotificationApp::new(cfg, HeadlessPresenter::new_connected(), t0);

    let mut bgra = vec![0u8; 64 * 64 * 4];
    for px in bgra.as_chunks_mut::<4>().0 {
        *px = [30, 140, 240, 255];
    }
    // Verify `AppIcon::from_bgra8_owned` directly zeroes outer corner alpha and preserves center.
    let direct_icon = AppIcon::from_bgra8_owned(64, 64, bgra.clone(), 1).expect("bgra icon");
    assert_eq!(&direct_icon.bgra[0..4], &[0, 0, 0, 0]);
    let center_off = (32 * 64 + 32) * 4;
    assert_eq!(&direct_icon.bgra[center_off..center_off + 4], &[30, 140, 240, 255]);

    let img = NotificationImage::app_logo_bgra8(64, 64, bgra);

    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(901, "com.test.rawbgra", "RawBGRA", "Title", "Body"),
            icon: Some(img),
        },
        t0 + Duration::from_millis(50),
        SystemTime::now(),
    );

    assert_eq!(app.presenter().submit_count, 1);
    assert!(
        app.cached_icon_apps_handle()
            .lock()
            .unwrap()
            .contains("com.test.rawbgra")
    );
    assert!(AppIcon::from_bgra8_owned(256, 256, vec![0u8; 256 * 256 * 4], 1).is_none());
}

#[test]
fn dashboard_backend_selector_syncs_live_with_fallback_and_blocks_unavailable() {
    use std::sync::mpsc;
    use vr_notifications::config::ListenerBackendMode;
    use vr_notifications::platform::{ActiveListenerBackend, BackendStatus, ListenerCommand};
    use vr_notifications::ui::dashboard::ControlId;

    let t0 = Instant::now();
    let sys = SystemTime::now();
    let cfg = AppConfig::default().validated();
    let mut app = NotificationApp::new(cfg, HeadlessPresenter::new_connected(), t0);

    let (cmd_tx, cmd_rx) = mpsc::channel::<ListenerCommand>();
    app.set_listener_control(
        cmd_tx,
        BackendStatus {
            active: Some(ActiveListenerBackend::WinRt),
            winrt_available: true,
            wpndb_available: true,
        },
    );

    // 1. Open Dashboard and switch to Appearance & Behavior tab.
    app.presenter_mut().dashboard_visible = true;
    app.presenter_mut().dashboard_tab_active = true;
    let t1 = t0 + Duration::from_secs(3);
    app.tick(t1, sys);
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 400.0, y: 112.0 });
    let t2 = t1 + Duration::from_millis(60);
    app.tick(t2, sys);
    assert!(app.dashboard_state().is_control_enabled(ControlId::BackendAuto));
    assert!(app.dashboard_state().is_control_enabled(ControlId::BackendWinRt));
    assert!(app.dashboard_state().is_control_enabled(ControlId::BackendWpnDb));

    // 2. Click WpnDB (x=890, y=574) -> staged changes only, zero ListenerCommand sent before Apply.
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 890.0, y: 574.0 });
    let t3 = t2 + Duration::from_millis(60);
    app.tick(t3, sys);
    assert_eq!(app.dashboard_status(), PersistenceStatus::UnappliedAndUnsaved);
    assert_eq!(
        app.dashboard_state().staged.behavior.listener_backend,
        ListenerBackendMode::WpnDb
    );
    assert!(cmd_rx.try_recv().is_err(), "backend switch must wait for explicit Apply/Save");

    // 3. Click Apply (x=788, y=660) -> sends SetBackendMode(WpnDb) immediately.
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 788.0, y: 660.0 });
    let t4 = t3 + Duration::from_millis(60);
    app.tick(t4, sys);
    assert_eq!(
        cmd_rx.try_recv(),
        Ok(ListenerCommand::SetBackendMode(ListenerBackendMode::WpnDb))
    );
    assert_eq!(app.config().behavior.listener_backend, ListenerBackendMode::WpnDb);

    // 4. Simulate runtime Dev Mode / WinRT revocation while Dashboard tab is open.
    let submits_before_revoke = app.presenter().dashboard_submit_count;
    let t5 = t4 + Duration::from_millis(60);
    app.handle_platform_event(
        PlatformEvent::BackendStatusChanged(BackendStatus {
            active: Some(ActiveListenerBackend::WpnDb),
            winrt_available: false,
            wpndb_available: true,
        }),
        t5,
        sys,
    );
    app.tick(t5, sys);
    assert_eq!(
        app.presenter().dashboard_submit_count,
        submits_before_revoke + 1,
        "live BackendStatusChanged while Appearance tab is open must redraw immediately"
    );
    assert!(
        !app.dashboard_state().is_control_enabled(ControlId::BackendWinRt),
        "revoked WinRT backend must be disabled"
    );

    // 5. Clicking grayed-out WinRT (x=698, y=574) must be completely non-selectable (0 redraws, 0 mutation).
    let submits_after_revoke = app.presenter().dashboard_submit_count;
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 698.0, y: 574.0 });
    let t6 = t5 + Duration::from_millis(60);
    app.tick(t6, sys);
    assert_eq!(app.presenter().dashboard_submit_count, submits_after_revoke);
    assert_eq!(
        app.dashboard_state().staged.behavior.listener_backend,
        ListenerBackendMode::WpnDb
    );
    assert!(cmd_rx.try_recv().is_err());

    // 6. Simulate WinRT recovery -> WinRT becomes selectable again and Apply dispatches switch.
    let t7 = t6 + Duration::from_millis(60);
    app.handle_platform_event(
        PlatformEvent::BackendStatusChanged(BackendStatus {
            active: Some(ActiveListenerBackend::WpnDb),
            winrt_available: true,
            wpndb_available: true,
        }),
        t7,
        sys,
    );
    app.tick(t7, sys);
    assert!(app.dashboard_state().is_control_enabled(ControlId::BackendWinRt));

    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 698.0, y: 574.0 });
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 788.0, y: 660.0 });
    let t8 = t7 + Duration::from_millis(60);
    app.tick(t8, sys);
    assert_eq!(
        cmd_rx.try_recv(),
        Ok(ListenerCommand::SetBackendMode(ListenerBackendMode::WinRt))
    );

    // 7. Clicking Defaults resets listener_backend back to Auto, and Apply dispatches SetBackendMode(Auto).
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 650.0, y: 660.0 });
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 788.0, y: 660.0 });
    let t9 = t8 + Duration::from_millis(60);
    app.tick(t9, sys);
    assert_eq!(
        app.dashboard_state().staged.behavior.listener_backend,
        ListenerBackendMode::Auto
    );
    assert_eq!(
        cmd_rx.try_recv(),
        Ok(ListenerCommand::SetBackendMode(ListenerBackendMode::Auto))
    );

    // 8. BackendStatusChanged on Placement tab (or while Dashboard closed) triggers 0 extra submits.
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 120.0, y: 112.0 });
    let t10 = t9 + Duration::from_millis(60);
    app.tick(t10, sys);
    let submits_on_placement = app.presenter().dashboard_submit_count;
    let t11 = t10 + Duration::from_millis(60);
    app.handle_platform_event(
        PlatformEvent::BackendStatusChanged(BackendStatus {
            active: Some(ActiveListenerBackend::WpnDb),
            winrt_available: false,
            wpndb_available: true,
        }),
        t11,
        sys,
    );
    app.tick(t11, sys);
    assert_eq!(
        app.presenter().dashboard_submit_count,
        submits_on_placement,
        "BackendStatusChanged on Placement tab must emit 0 redraws/submits"
    );

    // Close Dashboard tab -> BackendStatusChanged while closed also emits 0 submits.
    app.presenter_mut().dashboard_tab_active = false;
    let t12 = t11 + Duration::from_millis(60);
    app.tick(t12, sys);
    assert!(!app.dashboard_renderer_allocated());
    let submits_when_closed = app.presenter().dashboard_submit_count;
    let t13 = t12 + Duration::from_millis(60);
    app.handle_platform_event(
        PlatformEvent::BackendStatusChanged(BackendStatus {
            active: Some(ActiveListenerBackend::WinRt),
            winrt_available: true,
            wpndb_available: true,
        }),
        t13,
        sys,
    );
    app.tick(t13, sys);
    assert_eq!(app.presenter().dashboard_submit_count, submits_when_closed);
}

#[test]
fn dashboard_fallback_repaint_resubmits_cached_frame_without_throttle() {
    let mut cfg = AppConfig::default();
    cfg.behavior.steamvr_health_check_ms = 2_000;
    let presenter = HeadlessPresenter::new_connected();
    let t0 = Instant::now();
    let sys = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let mut app = NotificationApp::new(cfg, presenter, t0);

    app.presenter_mut().dashboard_visible = true;
    app.presenter_mut().dashboard_tab_active = true;
    let t_open = t0 + Duration::from_secs(3);
    app.tick(t_open, sys);
    assert_eq!(app.presenter().dashboard_submit_count, 1);

    app.presenter_mut().simulate_dashboard_repaint_needed = true;
    let t_fb = t_open + Duration::from_millis(16);
    app.tick(t_fb, sys);
    assert_eq!(
        app.presenter().dashboard_submit_count,
        2,
        "fallback repaint must bypass dirty check and 33 ms throttle"
    );
    assert!(!app.presenter().simulate_dashboard_repaint_needed);

    app.tick(t_fb + Duration::from_millis(16), sys);
    assert_eq!(app.presenter().dashboard_submit_count, 2);

    app.presenter_mut().simulate_dashboard_repaint_needed = true;
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::Hidden);
    app.tick(t_fb + Duration::from_millis(32), sys);
    assert_eq!(
        app.presenter().dashboard_submit_count,
        2,
        "Hidden must skip fallback resubmit"
    );
    assert!(!app.dashboard_renderer_allocated());
}

#[test]
fn legacy_premultiplied_alpha_normalizes_for_steamvr_without_dirtying_saved_status() {
    let t0 = Instant::now();

    // Legacy RON config with `premultiplied_alpha: false` + SteamVR-style presenter:
    // must normalize to `true` before `saved_config` capture so status stays `Saved`.
    let mut legacy_cfg = AppConfig::default();
    legacy_cfg.overlay.premultiplied_alpha = false;
    let mut steamvr_like = HeadlessPresenter::new_connected();
    steamvr_like.simulate_prefers_premultiplied_overlay_alpha = true;
    let app_premul = NotificationApp::new(legacy_cfg.clone(), steamvr_like, t0);
    assert!(app_premul.config().overlay.premultiplied_alpha);
    assert!(app_premul.saved_config().overlay.premultiplied_alpha);
    assert!(app_premul.dashboard_state().staged.overlay.premultiplied_alpha);
    assert_eq!(app_premul.dashboard_status(), PersistenceStatus::Saved);

    // Headless presenter (`prefers_premultiplied_overlay_alpha() == false`) preserves `false`.
    let headless = HeadlessPresenter::new_connected();
    let app_straight = NotificationApp::new(legacy_cfg, headless, t0);
    assert!(!app_straight.config().overlay.premultiplied_alpha);
    assert_eq!(app_straight.dashboard_status(), PersistenceStatus::Saved);
}

#[test]
fn dashboard_swap_due_at_wakes_tick_before_poll_interval() {
    let t0 = Instant::now();
    let sys = SystemTime::now();
    let mut app = NotificationApp::new(AppConfig::default(), HeadlessPresenter::new_connected(), t0);

    app.presenter_mut().dashboard_visible = true;
    app.presenter_mut().dashboard_tab_active = true;
    let t_open = t0 + Duration::from_secs(2);
    app.tick(t_open, sys);
    let polls_after_open = app.presenter().dashboard_poll_count;
    assert_eq!(app.presenter().dashboard_submit_count, 1);

    // Schedule an early post-vsync swap deadline 4 ms after `t_open` (well before 16 ms poll).
    let swap_at = t_open + Duration::from_millis(4);
    app.presenter_mut().simulated_dashboard_swap_due_at = Some(swap_at);
    assert_eq!(app.next_wait_duration(t_open), Duration::from_millis(4));

    // Before the deadline: tick does NOT poll early.
    app.tick(t_open + Duration::from_millis(3), sys);
    assert_eq!(app.presenter().dashboard_poll_count, polls_after_open);

    // At the deadline: tick MUST run sync_dashboard() -> poll_dashboard_events().
    app.tick(swap_at, sys);
    assert_eq!(app.presenter().dashboard_poll_count, polls_after_open + 1);
    app.presenter_mut().simulated_dashboard_swap_due_at = None;

    // Leaving dashboard ignores any stray swap deadline.
    app.presenter_mut().simulated_dashboard_swap_due_at = Some(swap_at + Duration::from_millis(2));
    app.presenter_mut().dashboard_tab_active = false;
    app.tick(swap_at + Duration::from_millis(20), sys);
    assert!(app.next_wait_duration(swap_at + Duration::from_millis(20)) > Duration::from_millis(50));
}

#[test]
fn dashboard_close_button_requests_clean_exit_without_allocating_or_reconnecting() {
    let t0 = Instant::now();
    let sys = SystemTime::now();
    let mut app = NotificationApp::new(AppConfig::default(), HeadlessPresenter::new_connected(), t0);

    // If Close was already requested before entering our tab, exit immediately without allocating.
    app.presenter_mut().dashboard_visible = true;
    app.presenter_mut().dashboard_tab_active = true;
    app.presenter_mut().simulate_close_requested = true;
    app.tick(t0 + Duration::from_secs(2), sys);
    assert!(app.exit_requested());
    assert!(!app.dashboard_renderer_allocated());
    assert!(app.presenter().connected);

    // While tab is active, Close triggers exit on the very next poll (not waiting for health check).
    let mut app2 = NotificationApp::new(AppConfig::default(), HeadlessPresenter::new_connected(), t0);
    app2.presenter_mut().dashboard_visible = true;
    app2.presenter_mut().dashboard_tab_active = true;
    let t_open = t0 + Duration::from_secs(2);
    app2.tick(t_open, sys);
    assert!(app2.dashboard_renderer_allocated());
    assert!(!app2.exit_requested());

    app2.presenter_mut().simulate_close_requested = true;
    app2.tick(t_open + Duration::from_millis(16), sys);
    assert!(app2.exit_requested());
    assert!(app2.presenter().connected);

    // Leaving dashboard when SteamVR hides the tab before our poll also exits cleanly and
    // causes `run_event_loop()` to break immediately and call `shutdown()`.
    let mut app3 = NotificationApp::new(AppConfig::default(), HeadlessPresenter::new_connected(), t0);
    app3.presenter_mut().dashboard_visible = true;
    app3.presenter_mut().dashboard_tab_active = true;
    let t_open3 = t0 + Duration::from_secs(2);
    app3.tick(t_open3, sys);
    assert!(app3.dashboard_renderer_allocated());
    app3.presenter_mut().dashboard_visible = false;
    app3.presenter_mut().simulate_close_requested = true;
    app3.tick(t_open3 + Duration::from_millis(16), sys);
    assert!(app3.exit_requested());
    let (_tx, rx) = std::sync::mpsc::channel();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    app3.run_event_loop(&rx, &stop);
    assert!(!app3.presenter().connected);
    assert!(!app3.dashboard_renderer_allocated());
}

#[test]
fn auto_updater_events_drive_same_startup_next_startup_and_loop_guard() {
    use std::path::PathBuf;
    use vr_notifications::config::UpdateInstallTiming;
    use vr_notifications::updater::{UpdateEvent, UpdateStatus};

    let t0 = Instant::now();
    let sys = SystemTime::now();
    let cfg = AppConfig::default().validated();
    assert!(cfg.updates.enabled);
    assert_eq!(cfg.updates.install_timing, UpdateInstallTiming::SameStartup);

    let pending = github_auto_updater::PendingUpdate {
        version: "0.4.0".to_owned(),
        staged_dir: PathBuf::from("staged-0.4.0"),
        exe_name: "notipop-vr.exe".to_owned(),
        exe_sha256: "0".repeat(64),
        archive_name: Some("notipop-vr-v0.4.0-win64.zip".to_owned()),
    };

    // 1. SameStartup auto_install_now = true -> schedules clean exit & pending install for main.rs popup.
    let mut app = NotificationApp::new(cfg.clone(), HeadlessPresenter::new_connected(), t0);
    app.handle_platform_event(
        PlatformEvent::Update(UpdateEvent::Staged {
            pending: pending.clone(),
            auto_install_now: true,
        }),
        t0 + Duration::from_millis(20),
        sys,
    );
    assert!(app.exit_requested());
    assert_eq!(
        app.dashboard_state().update_status,
        UpdateStatus::Installing {
            version: "0.4.0".to_owned()
        }
    );
    assert_eq!(app.take_pending_install(), Some(pending.clone()));

    // 2. NextStartup auto_install_now = false -> keeps running and queues notice card.
    let mut app_next = NotificationApp::new(cfg.clone(), HeadlessPresenter::new_connected(), t0);
    app_next.handle_platform_event(
        PlatformEvent::Update(UpdateEvent::Staged {
            pending: pending.clone(),
            auto_install_now: false,
        }),
        t0 + Duration::from_millis(20),
        sys,
    );
    assert!(!app_next.exit_requested());
    assert_eq!(app_next.presenter().submit_count, 1);
    assert_eq!(
        app_next.dashboard_state().update_status,
        UpdateStatus::ReadyNextStartup {
            version: "0.4.0".to_owned()
        }
    );

    // 3. Restart-loop guard: `--update-just-applied 0.4.0` stops re-install and surfaces error.
    let (tx, _rx) = std::sync::mpsc::sync_channel(8);
    let mut app_loop = NotificationApp::new(cfg, HeadlessPresenter::new_connected(), t0);
    app_loop.set_updater_context(
        tx,
        PathBuf::from("notipop-vr.exe"),
        "0.3.0".to_owned(),
        Some("0.4.0".to_owned()),
    );
    app_loop.handle_platform_event(
        PlatformEvent::Update(UpdateEvent::Staged {
            pending,
            auto_install_now: true,
        }),
        t0 + Duration::from_millis(20),
        sys,
    );
    assert!(!app_loop.exit_requested());
    assert!(app_loop.take_pending_install().is_none());
    assert!(matches!(
        app_loop.dashboard_state().update_status,
        UpdateStatus::Error { .. }
    ));
}

#[test]
fn inflight_image_budget_enforces_32mib_cap_and_hidebody_suppresses_body_images() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vr_notifications::notification::MAX_INFLIGHT_IMAGE_BYTES;
    use vr_notifications::platform::try_reserve_budget_bytes;

    // 1. Atomic 32 MiB reservation helper rejects over-budget requests and restores cleanly.
    assert_eq!(MAX_INFLIGHT_IMAGE_BYTES, 32 * 1024 * 1024);
    let counter = AtomicUsize::new(0);
    assert!(try_reserve_budget_bytes(&counter, 20 * 1024 * 1024, MAX_INFLIGHT_IMAGE_BYTES));
    assert!(try_reserve_budget_bytes(&counter, 12 * 1024 * 1024, MAX_INFLIGHT_IMAGE_BYTES));
    assert!(!try_reserve_budget_bytes(&counter, 1, MAX_INFLIGHT_IMAGE_BYTES));
    counter.fetch_sub(32 * 1024 * 1024, Ordering::AcqRel);
    assert!(try_reserve_budget_bytes(&counter, 1, MAX_INFLIGHT_IMAGE_BYTES));

    // 2. HideBody suppresses hero/inline body images (`is_body_image = true`) while keeping app icons.
    let t0 = Instant::now();
    let sys = SystemTime::now();
    let mut cfg = AppConfig::default();
    cfg.behavior.privacy_mode = PrivacyMode::HideBody;
    let mut app = NotificationApp::new(cfg, HeadlessPresenter::new_connected(), t0);

    let png_1x1: Vec<u8> = {
        let mut buf = Vec::new();
        let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([255, 0, 0, 255]));
        img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .unwrap();
        buf
    };
    let body_img = NotificationImage::custom_with_placement(
        "img:body_secret".to_owned(),
        png_1x1.clone(),
        false,
        false,
    );
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(501, "com.discord", "Discord", "Alex", "Secret"),
            icon: Some(body_img),
        },
        t0 + Duration::from_millis(10),
        sys,
    );
    assert_eq!(app.presenter().submit_count, 1);
    assert_eq!(
        app.render_stats().cached_textures,
        0,
        "HideBody must suppress hero/inline body images (zero uploaded icon textures)"
    );

    // Positive control: `appLogoOverride` (`is_app_logo_override = true`) IS still allowed under HideBody.
    let avatar_img = NotificationImage::custom_with_placement(
        "img:avatar_ok".to_owned(),
        png_1x1,
        true,
        true,
    );
    app.handle_platform_event(
        PlatformEvent::NotificationArrived {
            notification: make_notif(502, "com.discord", "Discord", "Alex", "Secret 2"),
            icon: Some(avatar_img),
        },
        t0 + Duration::from_secs(10),
        sys,
    );
    assert_eq!(
        app.render_stats().cached_textures,
        1,
        "HideBody must still allow appLogoOverride avatars"
    );

    // 3. Toggling DND ON and clicking Apply clears the active notification immediately.
    app.presenter_mut().dashboard_visible = true;
    app.presenter_mut().dashboard_tab_active = true;
    let t_open = t0 + Duration::from_secs(3);
    app.tick(t_open, sys);
    assert!(app.dashboard_renderer_allocated());
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 400.0, y: 112.0 }); // Appearance tab
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 320.0, y: 510.0 }); // DND toggle
    app.presenter_mut()
        .dashboard_events
        .push(DashboardEvent::PointerDown { x: 788.0, y: 660.0 }); // Apply
    app.tick(t_open + Duration::from_millis(50), sys);
    assert!(app.config().behavior.do_not_disturb);
    assert!(app.active_notification_id().is_none(), "enabling DND must clear active notification");
}
