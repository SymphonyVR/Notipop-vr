use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use vr_notifications::config::OverlayConfig;
use vr_notifications::notification::{AppIcon, IconCache, Notification, NotificationId};
use vr_notifications::ui::EmbeddedNotificationRenderer;
use vr_notifications::ui::render::{
    CasBenchBackend, bench_apply_cas_sharpen, bench_cas_scratch_len,
};

struct CountingAlloc;

static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static DEALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static DEALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

// SAFETY: Delegates directly to `std::alloc::System` while recording atomic counters.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        DEALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        DEALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        DEALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        DEALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn reset_alloc_counters() {
    ALLOC_COUNT.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
    DEALLOC_COUNT.store(0, Ordering::Relaxed);
    DEALLOC_BYTES.store(0, Ordering::Relaxed);
}

fn read_alloc_counters() -> (u64, u64, i64) {
    let allocs = ALLOC_COUNT.load(Ordering::Relaxed);
    let alloc_bytes = ALLOC_BYTES.load(Ordering::Relaxed);
    let dealloc_bytes = DEALLOC_BYTES.load(Ordering::Relaxed);
    (allocs, alloc_bytes, alloc_bytes as i64 - dealloc_bytes as i64)
}

fn main() {
    let icon_rgba = vec![96u8; 64 * 64 * 4];
    let icon = AppIcon::from_rgba8(64, 64, &icon_rgba, 1).expect("icon");

    let base_time = SystemTime::now();
    let english_batch: Vec<Notification> = (0..200u64)
        .map(|i| Notification {
            id: NotificationId(1_000 + i),
            app_id: format!("com.squirrel.Discord.App{}", i % 8),
            app_name: format!("Discord {}", i % 8),
            title: format!("Alex #{i}"),
            body: format!(
                "Are you joining us in VR tonight? Lobby #{i} starts in {} minutes.",
                (i % 15) + 1
            ),
            created_at: base_time - Duration::from_secs((i % 5) * 60),
            icon_key: None,
        })
        .collect();

    let multilingual_batch: Vec<Notification> = (0..200u64)
        .map(|i| Notification {
            id: NotificationId(2_000 + i),
            app_id: format!("com.chat.global{}", i % 8),
            app_name: format!("グローバルチャット {}", i % 8),
            title: format!("VRイベント通知 #{i} 🚀"),
            body: format!(
                "新しいワールド #{i} が開きました！Ready for session #{i}? 参加しましょう ✨"
            ),
            created_at: base_time - Duration::from_secs((i % 5) * 60),
            icon_key: None,
        })
        .collect();

    println!("=== VR Notification System — NexaEngine Embedded Benchmark (Distinct Text) ===");

    // 0. Isolated CPU CAS microbenchmark (outside cosmic_text shaping) comparing Scalar vs
    //    fearless_simd Baseline (SSE2) vs Native (AVX2) at both 648x204 and 1024x320.
    println!("\n--- Isolated CPU CAS Microbenchmark (n=500 passes, strength=0.35) ---");
    for (w, h) in [(648u32, 204u32), (1024u32, 320u32)] {
        let sc = bench_isolated_cas(CasBenchBackend::Scalar, w, h, 0.35, 500);
        let bl = bench_isolated_cas(CasBenchBackend::SimdBaseline, w, h, 0.35, 500);
        let nv = bench_isolated_cas(CasBenchBackend::SimdNative, w, h, 0.35, 500);
        println!(
            "  {w}x{h} | Scalar: med={:.1} us p95={:.1} us p99={:.1} us (allocs={}) | Baseline: med={:.1} us ({:.2}x) | Native(AVX2): med={:.1} us p95={:.1} us p99={:.1} us ({:.2}x vs Scalar, allocs={})",
            sc.0,
            sc.1,
            sc.2,
            sc.3,
            bl.0,
            sc.0 / bl.0.max(0.001),
            nv.0,
            nv.1,
            nv.2,
            sc.0 / nv.0.max(0.001),
            nv.3,
        );
    }

    let mem_pre_profiles = process_memory_info();

    // Pre-warm canonical nexa_font global fontdb/SWASH_CACHE across ALL 200 distinct strings
    // at EVERY benchmark resolution BEFORE timing so every profile runs at 100% equivalent
    // global-cache work (eliminating resolution-keyed SWASH_CACHE skew).
    for (w, h) in [(1024u32, 256u32), (1024u32, 320u32), (648u32, 204u32)] {
        let mut prewarm = EmbeddedNotificationRenderer::new(&OverlayConfig {
            width_px: w,
            height_px: h,
            sharpen_strength: 0.0,
            ..Default::default()
        });
        for notif in &english_batch {
            let _ = prewarm.render_notification(notif, Some(&icon), base_time);
        }
        for notif in &multilingual_batch {
            let _ = prewarm.render_notification(notif, Some(&icon), base_time);
        }
    }

    // 1. Baseline 1024x256 (CAS = 0.0)
    run_profile(
        "Baseline 1024x256 (CAS=0.00)",
        OverlayConfig {
            width_px: 1024,
            height_px: 256,
            sharpen_strength: 0.0,
            ..Default::default()
        },
        &english_batch,
        &multilingual_batch,
        &icon,
        base_time,
    );

    // 2. Accessible 1024x320 (CAS = 0.0) vs (CAS = 0.35) to isolate exact CAS cost & 0 alloc delta.
    run_profile(
        "Accessible 1024x320 (CAS=0.00)",
        OverlayConfig {
            width_px: 1024,
            height_px: 320,
            sharpen_strength: 0.0,
            ..Default::default()
        },
        &english_batch,
        &multilingual_batch,
        &icon,
        base_time,
    );
    let mut renderer_1024 = run_profile(
        "Accessible 1024x320 (CAS=0.35)",
        OverlayConfig {
            width_px: 1024,
            height_px: 320,
            sharpen_strength: 0.35,
            ..Default::default()
        },
        &english_batch,
        &multilingual_batch,
        &icon,
        base_time,
    );

    // 3. HMD-PPD-matched Pico Neo 3 Pro profile: 648x204 (CAS = 0.00 vs CAS = 0.35).
    run_profile(
        "HMD-Matched 648x204 (CAS=0.00)",
        OverlayConfig {
            width_px: 648,
            height_px: 204,
            sharpen_strength: 0.0,
            ..Default::default()
        },
        &english_batch,
        &multilingual_batch,
        &icon,
        base_time,
    );
    let hmd_cfg = OverlayConfig {
        width_px: 648,
        height_px: 204,
        sharpen_strength: 0.35,
        ..Default::default()
    };
    let mut renderer_648 = run_profile(
        "HMD-Matched 648x204 (CAS=0.35)",
        hmd_cfg,
        &english_batch,
        &multilingual_batch,
        &icon,
        base_time,
    );

    // Repeated-notification steady-state allocation check (identical notification re-rendered 50x).
    let _ = renderer_648.render_notification(&english_batch[0], Some(&icon), base_time);
    reset_alloc_counters();
    for _ in 0..50 {
        let bytes = renderer_648.render_notification(&english_batch[0], Some(&icon), base_time);
        std::hint::black_box(bytes);
    }
    let (rep_allocs, rep_bytes, rep_net) = read_alloc_counters();
    println!(
        "\nSteady-State Repeated Notification (n=50 @ 648x204, CAS=0.35): allocs = {rep_allocs} ({rep_bytes} B, net = {rep_net:+} B)"
    );

    // Populate a full 64-entry IconCache (128x128 BGRA8 = 4 MiB) + 300 distinct renders
    // at BOTH 648x204 and 1024x320 to verify worst-case memory bounds against <=32 MiB.
    let mut icon_cache = IconCache::new(64);
    let large_rgba = vec![120u8; 128 * 128 * 4];
    for i in 0..64 {
        let key = format!("com.bench.app{i}");
        let ic = AppIcon::from_rgba8(128, 128, &large_rgba, 0).expect("128x128 icon");
        let _ = icon_cache.insert_icon(&key, ic);
    }

    let mem_before_burst = process_memory_info();
    for i in 0..300u64 {
        let key = format!("com.bench.app{}", i % 64);
        let cached = icon_cache.get(&key);
        let burst = Notification {
            id: NotificationId(10_000 + i),
            app_id: key,
            app_name: format!("BenchApp {}", i % 64),
            title: format!("Burst Message #{i}"),
            body: format!("Repeated burst payload iteration {i} for memory qualification."),
            created_at: base_time,
            icon_key: None,
        };
        let bytes = renderer_648.render_notification(&burst, cached.as_deref(), base_time);
        std::hint::black_box(bytes);
    }
    let mem_after_648 = process_memory_info();

    for i in 0..300u64 {
        let key = format!("com.bench.app{}", i % 64);
        let cached = icon_cache.get(&key);
        let burst = Notification {
            id: NotificationId(20_000 + i),
            app_id: key,
            app_name: format!("BenchApp {}", i % 64),
            title: format!("Burst Message #{i}"),
            body: format!("Repeated burst payload iteration {i} for memory qualification."),
            created_at: base_time,
            icon_key: None,
        };
        let bytes = renderer_1024.render_notification(&burst, cached.as_deref(), base_time);
        std::hint::black_box(bytes);
    }
    let mem_after_1024 = process_memory_info();

    if let Some(m) = mem_pre_profiles {
        print_memory_line("Memory (pre-profiles baseline)", m);
    }
    if let Some(m) = mem_before_burst {
        print_memory_line("Memory (after 5 profiles + 64x 128px icons)", m);
    }
    if let Some(m) = mem_after_648 {
        print_memory_line("Memory (after 300 burst renders @ 648x204)", m);
    }
    if let Some(m) = mem_after_1024 {
        print_memory_line("Memory (after 300 burst renders @ 1024x320)", m);
    }

    // 4. Lazy DashboardRenderer benchmark (1024x720 RGBA8): warm slider-drag latency, allocs,
    //    and exact process memory before open -> active -> after drop.
    {
        use vr_notifications::config::AppConfig;
        use vr_notifications::ui::{DashboardRenderer, DashboardState};
        use vr_notifications::vr::DashboardEvent;

        let cfg = AppConfig::default().validated();
        let mut state = DashboardState::new(&cfg);
        state.on_enter_tab();

        let mem_dash_before = process_memory_info();
        let mut dash = DashboardRenderer::new();
        let cold_t0 = Instant::now();
        let res = (cfg.overlay.width_px, cfg.overlay.height_px);
        let cold_bytes = dash.render(&state, &cfg, &cfg, res);
        std::hint::black_box(cold_bytes);
        let cold_ms = cold_t0.elapsed().as_secs_f64() * 1000.0;
        let mem_dash_active = process_memory_info();

        // Separate status-transition drag (Saved <-> UnappliedAndUnsaved, 4 rects across header/footer)
        // from pure warmed steady-state single-slider drag (n=500, strictly away from default 0.85 m).
        let mut transition_samples = Vec::with_capacity(60);
        for i in 0..60u32 {
            // Alternate between default x=384 (0.85 m -> Saved) and x=650 (UnappliedAndUnsaved).
            let x = if i % 2 == 0 { 650.0 } else { 384.0 };
            let _ = state.handle_event(DashboardEvent::PointerDown { x, y: 316.0 });
            let t0 = Instant::now();
            let bytes = dash.render(&state, &cfg, &cfg, res);
            std::hint::black_box(bytes);
            transition_samples.push(t0.elapsed());
        }
        transition_samples.sort_unstable();

        // Warm steady-state drag strictly above default x=450 (15 px > 10.32 px/step ensures every move updates).
        let _ = state.handle_event(DashboardEvent::PointerDown { x: 490.0, y: 316.0 });
        let _ = dash.render(&state, &cfg, &cfg, res);
        let mut samples = Vec::with_capacity(500);
        reset_alloc_counters();
        for i in 0..500u32 {
            let x = 490.0 + ((i + 1) % 20) as f32 * 15.0;
            let _ = state.handle_event(DashboardEvent::PointerMove { x, y: 316.0 });
            let t0 = Instant::now();
            let bytes = dash.render(&state, &cfg, &cfg, res);
            std::hint::black_box(bytes);
            samples.push(t0.elapsed());
        }
        let (dash_allocs, dash_bytes, dash_net) = read_alloc_counters();
        samples.sort_unstable();
        drop(dash);
        let mem_dash_after = process_memory_info();

        // Multi-cycle (50x) open/drag/drop stability check confirming plateaued memory (zero leak).
        reset_alloc_counters();
        for _ in 0..25 {
            let mut d = DashboardRenderer::new();
            let _ = state.handle_event(DashboardEvent::PointerDown { x: 420.0, y: 316.0 });
            let b = d.render(&state, &cfg, &cfg, res);
            std::hint::black_box(b);
            let _ = state.handle_event(DashboardEvent::PointerDown { x: 640.0, y: 316.0 });
            let b = d.render(&state, &cfg, &cfg, res);
            std::hint::black_box(b);
        }
        let (_, _, net_first_25) = read_alloc_counters();
        let mem_dash_after_25x = process_memory_info();

        reset_alloc_counters();
        for _ in 0..25 {
            let mut d = DashboardRenderer::new();
            let _ = state.handle_event(DashboardEvent::PointerDown { x: 420.0, y: 316.0 });
            let b = d.render(&state, &cfg, &cfg, res);
            std::hint::black_box(b);
            let _ = state.handle_event(DashboardEvent::PointerDown { x: 640.0, y: 316.0 });
            let b = d.render(&state, &cfg, &cfg, res);
            std::hint::black_box(b);
        }
        let (_, _, net_next_25) = read_alloc_counters();
        let mem_dash_after_50x = process_memory_info();

        println!(
            "\n[Dashboard 1024x720 Reactive Slider Drag] cold = {:.2} ms | warm (n=500): med = {:.3} ms | p95 = {:.3} ms | p99 = {:.3} ms | max = {:.3} ms | allocs/step = {:.1} ({:.1} KiB, net {:+.1} B/step)",
            cold_ms,
            percentile_ms(&samples, 0.50),
            percentile_ms(&samples, 0.95),
            percentile_ms(&samples, 0.99),
            samples.last().map_or(0.0, |d| d.as_secs_f64() * 1000.0),
            dash_allocs as f64 / 500.0,
            (dash_bytes as f64 / 500.0) / 1024.0,
            dash_net as f64 / 500.0,
        );
        println!(
            "Dashboard Status-Transition Drag (Saved<->Unapplied, n=60, 4 rects): med = {:.3} ms | p95 = {:.3} ms | p99 = {:.3} ms | max = {:.3} ms",
            percentile_ms(&transition_samples, 0.50),
            percentile_ms(&transition_samples, 0.95),
            percentile_ms(&transition_samples, 0.99),
            transition_samples.last().map_or(0.0, |d| d.as_secs_f64() * 1000.0),
        );
        println!(
            "Dashboard 50x Open/Drag/Drop Net Heap: cycles 1..25 = {net_first_25:+} B | cycles 26..50 = {net_next_25:+} B"
        );
        if let Some(m) = mem_dash_before {
            print_memory_line("Dashboard Memory (before open)", m);
        }
        if let Some(m) = mem_dash_active {
            print_memory_line("Dashboard Memory (active 1024x720)", m);
        }
        if let Some(m) = mem_dash_after {
            print_memory_line("Dashboard Memory (after drop)", m);
        }
        if let Some(m) = mem_dash_after_25x {
            print_memory_line("Dashboard Memory (after 25x cycles)", m);
        }
        if let Some(m) = mem_dash_after_50x {
            print_memory_line("Dashboard Memory (after 50x cycles)", m);
        }
    }
}

fn bench_isolated_cas(
    backend: CasBenchBackend,
    width: u32,
    height: u32,
    strength: f32,
    iters: usize,
) -> (f64, f64, f64, u64) {
    let mut seed = 0x1234_5678_9ABC_DEF0u64;
    let source: Vec<u32> = (0..(width as usize * height as usize))
        .map(|_| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 16) as u32) & 0x00FF_FFFF
        })
        .collect();
    let mut words = source.clone();
    let mut scratch = vec![0u32; bench_cas_scratch_len(width)];

    for _ in 0..32 {
        bench_apply_cas_sharpen(backend, &mut words, &mut scratch, width, height, strength);
    }

    let mut samples = Vec::with_capacity(iters);
    reset_alloc_counters();
    for _ in 0..iters {
        let t0 = Instant::now();
        bench_apply_cas_sharpen(backend, &mut words, &mut scratch, width, height, strength);
        std::hint::black_box(&words);
        samples.push(t0.elapsed());
    }
    let (allocs, _, _) = read_alloc_counters();
    samples.sort_unstable();
    (
        percentile_ms(&samples, 0.50) * 1000.0,
        percentile_ms(&samples, 0.95) * 1000.0,
        percentile_ms(&samples, 0.99) * 1000.0,
        allocs,
    )
}

fn run_profile(
    label: &str,
    cfg: OverlayConfig,
    english_batch: &[Notification],
    multilingual_batch: &[Notification],
    icon: &AppIcon,
    base_time: SystemTime,
) -> EmbeddedNotificationRenderer {
    let mut renderer = EmbeddedNotificationRenderer::new(&cfg);
    let cold_t0 = Instant::now();
    let payload = renderer.render_notification(&english_batch[0], Some(icon), base_time);
    let cold_ms = cold_t0.elapsed().as_secs_f64() * 1000.0;
    let payload_bytes = payload.len();

    for i in 0..16 {
        let _ = renderer.render_notification(&english_batch[i], Some(icon), base_time);
        let _ = renderer.render_notification(&multilingual_batch[i], Some(icon), base_time);
    }

    let (eng_samples, eng_allocs, eng_alloc_bytes, eng_net) =
        measure_distinct_renders(&mut renderer, english_batch, icon, base_time);
    let (multi_samples, multi_allocs, multi_alloc_bytes, multi_net) =
        measure_distinct_renders(&mut renderer, multilingual_batch, icon, base_time);

    println!(
        "\n[{label}] {}x{} RGBA8 ({} B = {:.2} MiB, cold = {:.2} ms)",
        cfg.width_px,
        cfg.height_px,
        payload_bytes,
        payload_bytes as f64 / (1024.0 * 1024.0),
        cold_ms
    );
    println!(
        "  English      (n=200): median = {:.3} ms | p95 = {:.3} ms | p99 = {:.3} ms | max = {:.3} ms | allocs = {:.1} ({:.1} KiB, net {:+} B)",
        percentile_ms(&eng_samples, 0.50),
        percentile_ms(&eng_samples, 0.95),
        percentile_ms(&eng_samples, 0.99),
        eng_samples[eng_samples.len() - 1].as_secs_f64() * 1000.0,
        eng_allocs as f64 / eng_samples.len() as f64,
        (eng_alloc_bytes as f64 / eng_samples.len() as f64) / 1024.0,
        eng_net,
    );
    println!(
        "  Multilingual (n=200): median = {:.3} ms | p95 = {:.3} ms | p99 = {:.3} ms | max = {:.3} ms | allocs = {:.1} ({:.1} KiB, net {:+} B)",
        percentile_ms(&multi_samples, 0.50),
        percentile_ms(&multi_samples, 0.95),
        percentile_ms(&multi_samples, 0.99),
        multi_samples[multi_samples.len() - 1].as_secs_f64() * 1000.0,
        multi_allocs as f64 / multi_samples.len() as f64,
        (multi_alloc_bytes as f64 / multi_samples.len() as f64) / 1024.0,
        multi_net,
    );
    renderer
}

fn measure_distinct_renders(
    renderer: &mut EmbeddedNotificationRenderer,
    batch: &[Notification],
    icon: &AppIcon,
    now: SystemTime,
) -> (Vec<Duration>, u64, u64, i64) {
    let mut samples = Vec::with_capacity(batch.len());
    reset_alloc_counters();
    for notif in batch {
        let t0 = Instant::now();
        let bytes = renderer.render_notification(notif, Some(icon), now);
        std::hint::black_box(bytes);
        samples.push(t0.elapsed());
    }
    let (allocs, alloc_bytes, net_bytes) = read_alloc_counters();
    samples.sort_unstable();
    (samples, allocs, alloc_bytes, net_bytes)
}

fn percentile_ms(sorted: &[Duration], q: f64) -> f64 {
    let idx = (((sorted.len() as f64) * q).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len().saturating_sub(1));
    sorted[idx].as_secs_f64() * 1000.0
}

#[derive(Debug, Clone, Copy)]
struct MemorySample {
    private_usage: u64,
    working_set: u64,
    peak_working_set: u64,
    peak_pagefile: u64,
}

fn print_memory_line(label: &str, m: MemorySample) {
    let mib = 1024.0 * 1024.0;
    println!(
        "{label}: Private = {:.2} MiB | WorkingSet = {:.2} MiB | PeakWS = {:.2} MiB | PeakCommit = {:.2} MiB",
        m.private_usage as f64 / mib,
        m.working_set as f64 / mib,
        m.peak_working_set as f64 / mib,
        m.peak_pagefile as f64 / mib,
    );
}

#[cfg(target_os = "windows")]
fn process_memory_info() -> Option<MemorySample> {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: `counters` is initialized with `cb` set to exact struct size per Win32 docs.
    unsafe {
        let mut counters = PROCESS_MEMORY_COUNTERS_EX {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        let ok = GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
            counters.cb,
        );
        ok.ok()?;
        Some(MemorySample {
            private_usage: counters.PrivateUsage as u64,
            working_set: counters.WorkingSetSize as u64,
            peak_working_set: counters.PeakWorkingSetSize as u64,
            peak_pagefile: counters.PeakPagefileUsage as u64,
        })
    }
}

#[cfg(not(target_os = "windows"))]
fn process_memory_info() -> Option<MemorySample> {
    None
}
