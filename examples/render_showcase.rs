//! Deterministic GUI card showcase generator for Notipop-VR README & trailer assets.
//!
//! Renders every distinct notification card state, SteamVR Dashboard settings tab/state,
//! and the 128×128 SteamVR taskbar icon using the real NexaEngine Embedded CPU renderer
//! (`EmbeddedNotificationRenderer` and `DashboardRenderer`), with zero extra dependencies.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use image::imageops::{self, FilterType};
use image::{Rgba, RgbaImage};
use vr_notifications::app::build_preview_badge_icon;
use vr_notifications::config::{
    AppConfig, BehaviorConfig, ListenerBackendMode, PrivacyMode, TransitionStyle,
    UpdateInstallTiming,
};
use vr_notifications::notification::{
    AppIcon, FilterDecision, Notification, NotificationFilter, NotificationId,
};
use vr_notifications::platform::{ActiveListenerBackend, BackendStatus};
use vr_notifications::ui::{
    DASHBOARD_HEIGHT, DASHBOARD_WIDTH, DashboardRenderer, DashboardState, DashboardTab,
    EmbeddedNotificationRenderer,
};
use vr_notifications::updater::UpdateStatus;
use vr_notifications::vr::{build_dashboard_thumbnail_rgba8, compute_hmd_matched_resolution};

struct Args {
    out_dir: PathBuf,
    only: Option<String>,
    include_sheet: bool,
    write_manifest: bool,
    upscale: u32,
    hmd_res: (u32, u32),
    hmd_res_overridden: bool,
}

struct RenderedCard {
    filename: &'static str,
    category: &'static str,
    title: &'static str,
    description: &'static str,
    width: u32,
    height: u32,
    image: Option<RgbaImage>,
}

fn parse_args() -> Result<Args, String> {
    let mut out_dir = PathBuf::from("docs/assets/gui-cards");
    let mut only = None;
    let mut include_sheet = true;
    let mut write_manifest = false;
    let mut upscale = 1u32;
    let mut hmd_res = default_hmd_res();
    let mut hmd_res_overridden = false;

    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--out-dir" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--out-dir requires a directory path".to_owned())?;
                out_dir = PathBuf::from(val);
            }
            "--only" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--only requires a substring filter".to_owned())?;
                only = Some(val.to_ascii_lowercase());
            }
            "--no-sheet" => {
                include_sheet = false;
            }
            "--write-manifest" => {
                write_manifest = true;
            }
            "--upscale" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--upscale requires an integer factor (1..=4)".to_owned())?;
                let parsed: u32 = val
                    .parse()
                    .map_err(|_| format!("invalid --upscale value: {val}"))?;
                if !(1..=4).contains(&parsed) {
                    return Err(format!("--upscale must be between 1 and 4, got {parsed}"));
                }
                upscale = parsed;
            }
            "--hmd-res" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--hmd-res requires WxH (e.g. 640x200)".to_owned())?;
                let (w_s, h_s) = val
                    .split_once('x')
                    .or_else(|| val.split_once('X'))
                    .ok_or_else(|| format!("invalid --hmd-res value (expected WxH): {val}"))?;
                let w: u32 = w_s
                    .parse()
                    .map_err(|_| format!("invalid width in --hmd-res: {val}"))?;
                let h: u32 = h_s
                    .parse()
                    .map_err(|_| format!("invalid height in --hmd-res: {val}"))?;
                if !(256..=2048).contains(&w) || !(96..=1024).contains(&h) {
                    return Err(format!(
                        "--hmd-res must be within 256..=2048 x 96..=1024, got {w}x{h}"
                    ));
                }
                hmd_res = (w, h);
                hmd_res_overridden = true;
            }
            "-h" | "--help" => {
                println!(
                    "Notipop-VR GUI Card Showcase Generator\n\
                     \n\
                     USAGE:\n\
                       cargo run --release --example render_showcase -- [OPTIONS]\n\
                     \n\
                     OPTIONS:\n\
                       --out-dir <PATH>     Output directory (default: docs/assets/gui-cards)\n\
                       --only <SUBSTR>      Only generate cards whose filename matches SUBSTR\n\
                       --upscale <1..=4>    Optional Lanczos3 upscale factor for trailer assets\n\
                       --hmd-res <WxH>      Simulated HMD-matched resolution (default: Pico Neo 3 Pro)\n\
                       --write-manifest     Write cards.json metadata manifest in output directory\n\
                       --no-sheet           Skip generating gui-cards-sheet.png overview grid\n\
                       -h, --help           Show this help"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    Ok(Args {
        out_dir,
        only,
        include_sheet,
        write_manifest,
        upscale,
        hmd_res,
        hmd_res_overridden,
    })
}

fn default_hmd_res() -> (u32, u32) {
    let cfg = AppConfig::default().validated();
    // Pico Neo 3 Pro reference eye width (~2560 px) and horizontal FOV tan span (~2.30).
    compute_hmd_matched_resolution(2560, 2.30, &cfg.overlay).unwrap_or((640, 200))
}

fn wanted(only: Option<&str>, filename: &str) -> bool {
    match only {
        Some(filter) => filename.to_ascii_lowercase().contains(filter),
        None => true,
    }
}

fn maybe_upscale(img: RgbaImage, factor: u32) -> RgbaImage {
    if factor <= 1 {
        return img;
    }
    let nw = img.width().saturating_mul(factor);
    let nh = img.height().saturating_mul(factor);
    imageops::resize(&img, nw, nh, FilterType::Lanczos3)
}

fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn make_discord_badge_icon(revision: u64) -> AppIcon {
    let size = 512u32;
    let s = size as f32 / 192.0;
    let center = (size as f32) * 0.5 - 0.5;
    let radius = (size as f32) * 0.46;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = dx.hypot(dy);
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                let off = ((y * size + x) * 4) as usize;
                let a = (cov * 255.0 + 0.5) as u8;
                let lx = x as f32 / s;
                let ly = y as f32 / s;
                let in_glyph = (54.0..138.0).contains(&lx) && (66.0..114.0).contains(&ly);
                let in_tail = (66.0..90.0).contains(&lx) && (114.0..132.0).contains(&ly);
                if in_glyph || in_tail {
                    rgba[off..off + 4].copy_from_slice(&[248, 250, 252, a]);
                } else {
                    rgba[off..off + 4].copy_from_slice(&[88, 101, 242, a]);
                }
            }
        }
    }
    let img = RgbaImage::from_raw(size, size, rgba).expect("valid discord raw");
    let small = imageops::resize(&img, 192, 192, FilterType::Lanczos3);
    AppIcon::from_rgba8(192, 192, small.as_raw(), revision).expect("valid discord badge icon")
}

/// Full-bleed square gradient portrait demonstrating concentric rounded-corner masking.
fn make_fullbleed_square_icon(revision: u64) -> AppIcon {
    let size = 512u32;
    let s = size as f32 / 192.0;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let inv = 1.0 / (size as f32);
    for y in 0..size {
        for x in 0..size {
            let u = x as f32 * inv;
            let v = y as f32 * inv;
            let r = (24.0 + 210.0 * u + 40.0 * v).clamp(0.0, 255.0) as u8;
            let g = (180.0 - 95.0 * v + 45.0 * u).clamp(0.0, 255.0) as u8;
            let b = (240.0 - 70.0 * u + 15.0 * v).clamp(0.0, 255.0) as u8;
            let off = ((y * size + x) * 4) as usize;
            rgba[off..off + 4].copy_from_slice(&[r, g, b, 255]);
        }
    }
    // Smooth anti-aliased stylized mountain/sun horizon silhouette so the full-bleed corners are obvious.
    for y in 0..size {
        for x in 0..size {
            let px = x as f32;
            let py = y as f32;
            let off = ((y * size + x) * 4) as usize;
            let mut rgb = [rgba[off] as f32, rgba[off + 1] as f32, rgba[off + 2] as f32];
            let sun_cov = (22.0 * s + 0.5 - (px - 132.0 * s).hypot(py - 56.0 * s)).clamp(0.0, 1.0);
            if sun_cov > 0.0 {
                let s_px = lerp_rgb(rgb, [255.0, 244.0, 196.0], sun_cov);
                rgb = [s_px[0] as f32, s_px[1] as f32, s_px[2] as f32];
            }
            let ridge1 = 132.0 * s + (px - 58.0 * s).abs() * 0.72;
            let ridge2 = 114.0 * s + (px - 128.0 * s).abs() * 0.85;
            let ridge_cov = ((py - ridge1) / 1.0_f32.hypot(0.72) + 0.5)
                .clamp(0.0, 1.0)
                .max(((py - ridge2) / 1.0_f32.hypot(0.85) + 0.5).clamp(0.0, 1.0));
            let final_rgba = lerp_rgb(rgb, [18.0, 26.0, 46.0], ridge_cov);
            rgba[off..off + 4].copy_from_slice(&final_rgba);
        }
    }
    let img = RgbaImage::from_raw(size, size, rgba).expect("valid full-bleed raw");
    let small = imageops::resize(&img, 192, 192, FilterType::Lanczos3);
    AppIcon::from_rgba8(192, 192, small.as_raw(), revision).expect("valid full-bleed icon")
}

/// Encodes a synthetic avatar to PNG and runs it through `AppIcon::decode_encoded_with_options`
/// with `circle_crop = true` so the output matches Windows `hint-crop="circle"` rendering verbatim.
fn make_circle_avatar_icon(revision: u64) -> AppIcon {
    let size = 512u32;
    let s = size as f32 / 192.0;
    let mut img = RgbaImage::new(size, size);
    for (x, y, px) in img.enumerate_pixels_mut() {
        let u = x as f32 / size as f32;
        let v = y as f32 / size as f32;
        let r = (124.0 + 115.0 * (1.0 - v)).clamp(0.0, 255.0) as u8;
        let g = (52.0 + 96.0 * u).clamp(0.0, 255.0) as u8;
        let b = (168.0 + 72.0 * v).clamp(0.0, 255.0) as u8;
        let dx = x as f32 - 96.0 * s;
        let dy_head = y as f32 - 74.0 * s;
        let dy_body = y as f32 - 166.0 * s;
        let head_cov = (30.0 * s + 0.5 - dx.hypot(dy_head)).clamp(0.0, 1.0);
        let rx = 54.0 * s;
        let ry = 48.0 * s;
        let e = (dx / rx).hypot(dy_body / ry);
        let grad = (dx / (rx * rx)).hypot(dy_body / (ry * ry)).max(1e-6);
        let body_cov = ((1.0 - e) / grad + 0.5).clamp(0.0, 1.0);
        let cov = head_cov.max(body_cov);
        *px = Rgba(lerp_rgb([r as f32, g as f32, b as f32], [248.0, 250.0, 255.0], cov));
    }
    let mut png_bytes = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut png_bytes);
    img.write_to(&mut cursor, image::ImageFormat::Png)
        .expect("encode circle avatar PNG");
    AppIcon::decode_encoded_with_options(&png_bytes, 192, true, revision)
        .expect("decode circle avatar icon")
}

#[inline]
fn lerp_rgb(bg: [f32; 3], fg: [f32; 3], cov: f32) -> [u8; 4] {
    let t = cov.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    [
        (bg[0] * inv + fg[0] * t + 0.5).clamp(0.0, 255.0) as u8,
        (bg[1] * inv + fg[1] * t + 0.5).clamp(0.0, 255.0) as u8,
        (bg[2] * inv + fg[2] * t + 0.5).clamp(0.0, 255.0) as u8,
        255,
    ]
}

#[inline]
fn ring_coverage(dist: f32, inner_r: f32, outer_r: f32) -> f32 {
    let outer = (outer_r + 0.5 - dist).clamp(0.0, 1.0);
    let inner = (dist - inner_r + 0.5).clamp(0.0, 1.0);
    (outer + inner - 1.0).clamp(0.0, 1.0)
}

/// Crisp Steam-inspired dark-slate badge with anti-aliased connecting node rings.
fn make_steam_badge_icon(revision: u64) -> AppIcon {
    let size = 512u32;
    let s = size as f32 / 192.0;
    let center = (size as f32) * 0.5 - 0.5;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let v = y as f32 / size as f32;
            let outer_bg = [14.0, 24.0, 46.0];
            let disc_bg = [20.0 + 14.0 * v, 44.0 + 52.0 * v, 86.0 + 76.0 * v];
            let px = x as f32;
            let py = y as f32;
            let disc_cov = (90.0 * s + 0.5 - (px - center).hypot(py - center)).clamp(0.0, 1.0);
            let base = [
                outer_bg[0] * (1.0 - disc_cov) + disc_bg[0] * disc_cov,
                outer_bg[1] * (1.0 - disc_cov) + disc_bg[1] * disc_cov,
                outer_bg[2] * (1.0 - disc_cov) + disc_bg[2] * disc_cov,
            ];
            let d1 = (px - 118.0 * s).hypot(py - 72.0 * s);
            let d2 = (px - 72.0 * s).hypot(py - 122.0 * s);
            let ring1 = ring_coverage(d1, 18.0 * s, 30.0 * s).max((11.0 * s + 0.5 - d1).clamp(0.0, 1.0));
            let ring2 = ring_coverage(d2, 11.0 * s, 20.0 * s);
            let glyph_cov = ring1.max(ring2);
            let off = ((y * size + x) * 4) as usize;
            let px_rgba = lerp_rgb(base, [240.0, 246.0, 255.0], glyph_cov);
            rgba[off..off + 4].copy_from_slice(&px_rgba);
        }
    }
    let img = RgbaImage::from_raw(size, size, rgba).expect("valid steam raw");
    let small = imageops::resize(&img, 192, 192, FilterType::Lanczos3);
    AppIcon::from_rgba8(192, 192, small.as_raw(), revision).expect("valid steam badge icon")
}

fn render_notif_card(
    renderer: &mut EmbeddedNotificationRenderer,
    notif: &Notification,
    icon: Option<&AppIcon>,
    now_sys: SystemTime,
    upscale: u32,
) -> RgbaImage {
    let (w, h) = renderer.dimensions();
    let rgba = renderer.render_notification(notif, icon, now_sys);
    let img = RgbaImage::from_raw(w, h, rgba.to_vec()).expect("valid notification RGBA8 buffer");
    maybe_upscale(img, upscale)
}

fn render_dashboard_card(
    renderer: &mut DashboardRenderer,
    state: &DashboardState,
    active: &AppConfig,
    saved: &AppConfig,
    hmd_res: (u32, u32),
    upscale: u32,
) -> RgbaImage {
    let rgba = renderer.render(state, active, saved, hmd_res);
    let img = RgbaImage::from_raw(DASHBOARD_WIDTH, DASHBOARD_HEIGHT, rgba.to_vec())
        .expect("valid dashboard RGBA8 buffer");
    maybe_upscale(img, upscale)
}

fn apply_privacy(mode: PrivacyMode, notif: Notification) -> Notification {
    let behavior = BehaviorConfig {
        privacy_mode: mode,
        ..BehaviorConfig::default()
    };
    let mut filter = NotificationFilter::new(AppConfig::default().filter, &behavior);
    match filter.evaluate(notif, Instant::now()) {
        FilterDecision::Accept(clean) => clean,
        other => panic!("unexpected filter outcome for privacy showcase: {other:?}"),
    }
}

/// Alpha-composite `src` onto `dst` at `(dst_x, dst_y)` with straight alpha blending.
fn blit_alpha(dst: &mut RgbaImage, src: &RgbaImage, dst_x: u32, dst_y: u32) {
    let dw = dst.width();
    let dh = dst.height();
    let sw = src.width();
    let sh = src.height();
    for sy in 0..sh {
        let dy = dst_y + sy;
        if dy >= dh {
            break;
        }
        for sx in 0..sw {
            let dx = dst_x + sx;
            if dx >= dw {
                break;
            }
            let s = src.get_pixel(sx, sy).0;
            if s[3] == 0 {
                continue;
            }
            if s[3] == 255 {
                dst.put_pixel(dx, dy, Rgba(s));
                continue;
            }
            let d = dst.get_pixel(dx, dy).0;
            let sa = f32::from(s[3]) / 255.0;
            let inv = 1.0 - sa;
            let out_r = (f32::from(s[0]) * sa + f32::from(d[0]) * inv + 0.5).clamp(0.0, 255.0) as u8;
            let out_g = (f32::from(s[1]) * sa + f32::from(d[1]) * inv + 0.5).clamp(0.0, 255.0) as u8;
            let out_b = (f32::from(s[2]) * sa + f32::from(d[2]) * inv + 0.5).clamp(0.0, 255.0) as u8;
            dst.put_pixel(dx, dy, Rgba([out_r, out_g, out_b, 255]));
        }
    }
}

/// Render a clean dark-slate contact sheet showcasing every generated card side-by-side.
fn build_contact_sheet(cards: &[RenderedCard]) -> RgbaImage {
    const SHEET_W: u32 = 2240;
    const PAD: u32 = 40;
    const GAP: u32 = 28;
    const HALF_W: u32 = (SHEET_W - PAD * 2 - GAP) / 2;

    let mut notifs: Vec<&RenderedCard> = Vec::new();
    let mut dashboards: Vec<&RenderedCard> = Vec::new();
    let mut icons: Vec<&RenderedCard> = Vec::new();
    for card in cards {
        match card.category {
            "notification" => notifs.push(card),
            "dashboard" => dashboards.push(card),
            _ => icons.push(card),
        }
    }

    // Fixed cell heights scaled cleanly from native aspect ratios.
    let notif_cell_w: u32 = (HALF_W - GAP / 2).min(1024);
    let notif_cell_h: u32 = 320;
    let dash_cell_w: u32 = HALF_W;
    let dash_cell_h: u32 = (dash_cell_w * DASHBOARD_HEIGHT) / DASHBOARD_WIDTH;

    let notif_rows = notifs.len().div_ceil(2) as u32;
    let dash_rows = dashboards.len().div_ceil(2) as u32;

    let mut total_h = PAD;
    if !notifs.is_empty() {
        total_h += notif_rows * notif_cell_h + notif_rows.saturating_sub(1) * GAP + PAD;
    }
    if !dashboards.is_empty() {
        total_h += dash_rows * dash_cell_h + dash_rows.saturating_sub(1) * GAP + PAD;
    }
    if !icons.is_empty() {
        total_h += 192 + PAD;
    }
    total_h = total_h.max(256);

    let mut sheet = RgbaImage::new(SHEET_W, total_h);
    for (_x, y, px) in sheet.enumerate_pixels_mut() {
        let t = y as f32 / total_h as f32;
        let r = (14.0 - 6.0 * t).clamp(0.0, 255.0) as u8;
        let g = (20.0 - 8.0 * t).clamp(0.0, 255.0) as u8;
        let b = (34.0 - 14.0 * t).clamp(0.0, 255.0) as u8;
        *px = Rgba([r, g, b, 255]);
    }

    let mut cursor_y = PAD;
    if !notifs.is_empty() {
        for (idx, card) in notifs.iter().enumerate() {
            let Some(src_img) = card.image.as_ref() else {
                continue;
            };
            let col = (idx % 2) as u32;
            let row = (idx / 2) as u32;
            let cell_x = PAD + col * (HALF_W + GAP);
            let cell_y = cursor_y + row * (notif_cell_h + GAP);
            let scale = (notif_cell_w as f32 / src_img.width() as f32)
                .min(notif_cell_h as f32 / src_img.height() as f32)
                .min(1.0);
            let rw = ((src_img.width() as f32) * scale).round().max(1.0) as u32;
            let rh = ((src_img.height() as f32) * scale).round().max(1.0) as u32;
            let resized = if rw == src_img.width() && rh == src_img.height() {
                None
            } else {
                Some(imageops::resize(src_img, rw, rh, FilterType::Lanczos3))
            };
            let src = resized.as_ref().unwrap_or(src_img);
            let ox = cell_x + (HALF_W.saturating_sub(rw)) / 2;
            let oy = cell_y + (notif_cell_h.saturating_sub(rh)) / 2;
            blit_alpha(&mut sheet, src, ox, oy);
        }
        cursor_y += notif_rows * notif_cell_h + notif_rows.saturating_sub(1) * GAP + PAD;
    }

    if !dashboards.is_empty() {
        for (idx, card) in dashboards.iter().enumerate() {
            let Some(src_img) = card.image.as_ref() else {
                continue;
            };
            let col = (idx % 2) as u32;
            let row = (idx / 2) as u32;
            let cell_x = PAD + col * (HALF_W + GAP);
            let cell_y = cursor_y + row * (dash_cell_h + GAP);
            let resized = if src_img.width() == dash_cell_w && src_img.height() == dash_cell_h {
                None
            } else {
                Some(imageops::resize(
                    src_img,
                    dash_cell_w,
                    dash_cell_h,
                    FilterType::Lanczos3,
                ))
            };
            let src = resized.as_ref().unwrap_or(src_img);
            blit_alpha(&mut sheet, src, cell_x, cell_y);
        }
        cursor_y += dash_rows * dash_cell_h + dash_rows.saturating_sub(1) * GAP + PAD;
    }

    if !icons.is_empty() {
        let mut x = PAD;
        for card in icons {
            let Some(src_img) = card.image.as_ref() else {
                continue;
            };
            let thumb = if src_img.width() > 192 || src_img.height() > 192 {
                Some(imageops::resize(src_img, 192, 192, FilterType::Lanczos3))
            } else {
                None
            };
            let src = thumb.as_ref().unwrap_or(src_img);
            blit_alpha(&mut sheet, src, x, cursor_y);
            x += src.width() + GAP;
        }
    }

    sheet
}

fn write_manifest_json(path: &Path, cards: &[RenderedCard]) -> Result<(), String> {
    let mut out = String::from("[\n");
    for (i, card) in cards.iter().enumerate() {
        let comma = if i + 1 == cards.len() { "" } else { "," };
        let _ = writeln!(
            out,
            "  {{\n    \"file\": \"{}\",\n    \"category\": \"{}\",\n    \"title\": \"{}\",\n    \"description\": \"{}\",\n    \"width\": {},\n    \"height\": {}\n  }}{comma}",
            json_escape(card.filename),
            json_escape(card.category),
            json_escape(card.title),
            json_escape(card.description),
            card.width,
            card.height,
        );
    }
    out.push_str("]\n");
    fs::write(path, out).map_err(|e| format!("failed to write {}: {e}", path.display()))
}

fn main() -> Result<(), String> {
    let args = parse_args()?;
    fs::create_dir_all(&args.out_dir)
        .map_err(|e| format!("failed to create {}: {e}", args.out_dir.display()))?;

    let mut base_cfg = AppConfig::default().validated();
    // Standard PNG viewers expect straight (non-premultiplied) RGBA8.
    base_cfg.overlay.premultiplied_alpha = false;
    let now_sys = UNIX_EPOCH + Duration::from_secs(1_766_500_000);
    let only = args.only.as_deref();

    let base_w = base_cfg.overlay.width_px.clamp(256, 2048);
    let base_h = base_cfg.overlay.height_px.clamp(96, 1024);
    let (notif_w, notif_h, notif_post_upscale) =
        if base_w.saturating_mul(args.upscale) <= 2048 && base_h.saturating_mul(args.upscale) <= 1024
        {
            (base_w * args.upscale, base_h * args.upscale, 1)
        } else {
            (base_w, base_h, args.upscale)
        };
    let mut notif_renderer = if notif_post_upscale == 1 && args.upscale > 1 {
        EmbeddedNotificationRenderer::new_for_hmd(notif_w, notif_h, &base_cfg.overlay)
    } else {
        EmbeddedNotificationRenderer::new(&base_cfg.overlay)
    };
    let (hmd_w, hmd_h, hmd_post_upscale) =
        if args.hmd_res.0.saturating_mul(args.upscale) <= 2048
            && args.hmd_res.1.saturating_mul(args.upscale) <= 1024
        {
            (args.hmd_res.0 * args.upscale, args.hmd_res.1 * args.upscale, 1)
        } else {
            (args.hmd_res.0, args.hmd_res.1, args.upscale)
        };
    let mut hmd_renderer =
        EmbeddedNotificationRenderer::new_for_hmd(hmd_w, hmd_h, &base_cfg.overlay);
    let mut dash_renderer = DashboardRenderer::new();

    let discord_icon = make_discord_badge_icon(1);
    let preview_icon = build_preview_badge_icon();
    let fullbleed_icon = make_fullbleed_square_icon(2);
    let circle_icon = make_circle_avatar_icon(3);
    let steam_icon = make_steam_badge_icon(4);

    let mut cards: Vec<RenderedCard> = Vec::new();
    let mut push_card = |filename: &'static str,
                         category: &'static str,
                         title: &'static str,
                         description: &'static str,
                         image: RgbaImage|
     -> Result<(), String> {
        let out_path = args.out_dir.join(filename);
        let width = image.width();
        let height = image.height();
        image
            .save(&out_path)
            .map_err(|e| format!("failed to save {}: {e}", out_path.display()))?;
        println!("  [+] {filename:<42} {width}x{height}");
        cards.push(RenderedCard {
            filename,
            category,
            title,
            description,
            width,
            height,
            image: args.include_sheet.then_some(image),
        });
        Ok(())
    };

    // --- 1. Notification Cards (EmbeddedNotificationRenderer) ---
    let discord_notif = Notification {
        id: NotificationId(1),
        app_id: "com.squirrel.Discord.Discord".into(),
        app_name: "Discord".into(),
        title: "Alex".into(),
        body: "Are you joining us in VR tonight? Room opens in 5 minutes.".into(),
        created_at: now_sys,
        icon_key: None,
    };
    if wanted(only, "notification-discord.png") {
        let img = render_notif_card(
            &mut notif_renderer,
            &discord_notif,
            Some(&discord_icon),
            now_sys,
            notif_post_upscale,
        );
        push_card(
            "notification-discord.png",
            "notification",
            "Discord Notification",
            "Default 1024×320 accessible card with blurple accent, rounded badge icon, and CAS sharpening.",
            img,
        )?;
    }

    if wanted(only, "notification-discord-hmd-matched.png") {
        let img = render_notif_card(
            &mut hmd_renderer,
            &discord_notif,
            Some(&discord_icon),
            now_sys,
            hmd_post_upscale,
        );
        let desc = if args.hmd_res_overridden {
            "Scaled offscreen target rendered at custom --hmd-res override."
        } else {
            "Scaled offscreen target matched to Pico Neo 3 Pro angular density (~1.20× PPD oversample)."
        };
        push_card(
            "notification-discord-hmd-matched.png",
            "notification",
            "HMD-Matched PPD Card",
            desc,
            img,
        )?;
    }

    if wanted(only, "notification-preview.png") {
        let preview_notif = Notification {
            id: NotificationId(0),
            app_id: "nexavr.notifications.preview".into(),
            app_name: "Preview".into(),
            title: "Preview Card".into(),
            body: "Drag sliders to place this card in your POV.".into(),
            created_at: now_sys,
            icon_key: None,
        };
        let img = render_notif_card(
            &mut notif_renderer,
            &preview_notif,
            Some(&preview_icon),
            now_sys,
            notif_post_upscale,
        );
        push_card(
            "notification-preview.png",
            "notification",
            "Dashboard Preview Card",
            "Exact live 3D preview card displayed when adjusting position and size inside SteamVR.",
            img,
        )?;
    }

    if wanted(only, "notification-fullbleed-icon.png") {
        let notif = Notification {
            id: NotificationId(2),
            app_id: "app.vrchat.Client".into(),
            app_name: "VRChat".into(),
            title: "World Invite".into(),
            body: "Maya invited you to Midnight Rooftop (Friends+ instance).".into(),
            created_at: now_sys - Duration::from_secs(60),
            icon_key: Some("img:fullbleed".into()),
        };
        let img = render_notif_card(
            &mut notif_renderer,
            &notif,
            Some(&fullbleed_icon),
            now_sys,
            notif_post_upscale,
        );
        push_card(
            "notification-fullbleed-icon.png",
            "notification",
            "Full-Bleed Rounded Icon",
            "Concentric rounded-rect alpha masking clips full-bleed square images cleanly inside the frame.",
            img,
        )?;
    }

    if wanted(only, "notification-circle-avatar.png") {
        let notif = Notification {
            id: NotificationId(3),
            app_id: "com.tinyspeck.slackmacgap".into(),
            app_name: "Slack".into(),
            title: "Sam Rivera".into(),
            body: "Build v0.2.1 passed all checks — ready to hop into testing!".into(),
            created_at: now_sys - Duration::from_secs(120),
            icon_key: Some("img:circle".into()),
        };
        let img = render_notif_card(
            &mut notif_renderer,
            &notif,
            Some(&circle_icon),
            now_sys,
            notif_post_upscale,
        );
        push_card(
            "notification-circle-avatar.png",
            "notification",
            "Circular Avatar Crop",
            "Sender avatar processed through the real hint-crop=\"circle\" anti-aliased decoder path.",
            img,
        )?;
    }

    if wanted(only, "notification-steam.png") {
        let notif = Notification {
            id: NotificationId(4),
            app_id: "com.valvesoftware.Steam".into(),
            app_name: "Steam".into(),
            title: "Beat Saber".into(),
            body: "Chris invited you to a multiplayer lobby — pick a song and ready up.".into(),
            created_at: now_sys - Duration::from_secs(180),
            icon_key: None,
        };
        let img = render_notif_card(
            &mut notif_renderer,
            &notif,
            Some(&steam_icon),
            now_sys,
            notif_post_upscale,
        );
        push_card(
            "notification-steam.png",
            "notification",
            "Steam Invite Card",
            "Steam accent stripe and two-line wrapping with 3m ago relative timestamp.",
            img,
        )?;
    }

    if wanted(only, "notification-monogram-fallback.png") {
        let notif = Notification {
            id: NotificationId(5),
            app_id: "com.microsoft.Outlook".into(),
            app_name: "Outlook".into(),
            title: "Weekend VR Meetup".into(),
            body: "Calendar reminder: Saturday 8:00 PM EST — lobby link inside.".into(),
            created_at: now_sys - Duration::from_secs(300),
            icon_key: None,
        };
        let img = render_notif_card(
            &mut notif_renderer,
            &notif,
            None,
            now_sys,
            notif_post_upscale,
        );
        push_card(
            "notification-monogram-fallback.png",
            "notification",
            "Monogram Fallback",
            "Automatic crisp uppercase monogram glyph when no app logo or custom image is available.",
            img,
        )?;
    }

    if wanted(only, "notification-multilingual.png") {
        let notif = Notification {
            id: NotificationId(6),
            app_id: "com.squirrel.Discord.Discord".into(),
            app_name: "Discord".into(),
            title: "ハルカ (Haruka)".into(),
            body: "今日はVRで一緒に遊びませんか？新しいワールドが開きました！楽しみにしてます。"
                .into(),
            created_at: now_sys,
            icon_key: None,
        };
        let img = render_notif_card(
            &mut notif_renderer,
            &notif,
            Some(&discord_icon),
            now_sys,
            notif_post_upscale,
        );
        push_card(
            "notification-multilingual.png",
            "notification",
            "Multilingual CJK Text",
            "Embedded Noto Sans JP fallback font with East-Asian cell-width wrapping and ellipsis.",
            img,
        )?;
    }

    if wanted(only, "notification-privacy-body.png") {
        let notif = apply_privacy(PrivacyMode::HideBody, discord_notif.clone());
        let img = render_notif_card(
            &mut notif_renderer,
            &notif,
            Some(&discord_icon),
            now_sys,
            notif_post_upscale,
        );
        push_card(
            "notification-privacy-body.png",
            "notification",
            "Privacy Mode: Hide Body",
            "Redacts message contents while keeping the app name and sender visible.",
            img,
        )?;
    }

    if wanted(only, "notification-privacy-all.png") {
        let notif = apply_privacy(PrivacyMode::HideTitleAndBody, discord_notif);
        let img = render_notif_card(
            &mut notif_renderer,
            &notif,
            None,
            now_sys,
            notif_post_upscale,
        );
        push_card(
            "notification-privacy-all.png",
            "notification",
            "Privacy Mode: Hide All",
            "Masks title, body, and custom avatar art to keep incoming alerts completely private.",
            img,
        )?;
    }

    // --- 2. SteamVR Dashboard Settings Panels (DashboardRenderer) ---
    let winrt_active_status = BackendStatus {
        active: Some(ActiveListenerBackend::WinRt),
        winrt_available: true,
        wpndb_available: true,
    };
    let wpndb_fallback_status = BackendStatus {
        active: Some(ActiveListenerBackend::WpnDb),
        winrt_available: false,
        wpndb_available: true,
    };
    let wpndb_active_status = BackendStatus {
        active: Some(ActiveListenerBackend::WpnDb),
        winrt_available: false,
        wpndb_available: true,
    };

    if wanted(only, "dashboard-placement-saved.png") {
        let mut state = DashboardState::new(&base_cfg);
        state.on_enter_tab();
        state.set_backend_status(winrt_active_status);
        let img = render_dashboard_card(
            &mut dash_renderer,
            &state,
            &base_cfg,
            &base_cfg,
            args.hmd_res,
            args.upscale,
        );
        push_card(
            "dashboard-placement-saved.png",
            "dashboard",
            "Dashboard — Placement (Saved)",
            "SteamVR Dashboard Placement & Size tab in clean Saved to disk state.",
            img,
        )?;
    }

    if wanted(only, "dashboard-placement-unapplied.png") {
        let mut state = DashboardState::new(&base_cfg);
        state.on_enter_tab();
        state.set_backend_status(winrt_active_status);
        state.staged.overlay.position_meters = [-0.34, -0.34, -0.88];
        state.staged.overlay.pitch_deg = -20.0;
        state.staged.overlay.yaw_deg = 21.0;
        state.staged.overlay.physical_width_meters = 0.48;
        let img = render_dashboard_card(
            &mut dash_renderer,
            &state,
            &base_cfg,
            &base_cfg,
            args.hmd_res,
            args.upscale,
        );
        push_card(
            "dashboard-placement-unapplied.png",
            "dashboard",
            "Dashboard — Placement (Unapplied)",
            "Live preview edits showing the amber Unapplied & unsaved badge with highlighted Apply and Save buttons.",
            img,
        )?;
    }

    if wanted(only, "dashboard-placement-applied-unsaved.png") {
        let mut active_cfg = base_cfg.clone();
        active_cfg.overlay.position_meters = [0.34, -0.34, -0.88];
        active_cfg.overlay.pitch_deg = -20.0;
        active_cfg.overlay.yaw_deg = -21.0;
        let mut state = DashboardState::new(&active_cfg);
        state.on_enter_tab();
        state.set_backend_status(winrt_active_status);
        let img = render_dashboard_card(
            &mut dash_renderer,
            &state,
            &active_cfg,
            &base_cfg,
            args.hmd_res,
            args.upscale,
        );
        push_card(
            "dashboard-placement-applied-unsaved.png",
            "dashboard",
            "Dashboard — Placement (Applied)",
            "Applied in memory without disk churn — blue Applied — NOT saved to disk banner.",
            img,
        )?;
    }

    if wanted(only, "dashboard-appearance-winrt.png") {
        let mut state = DashboardState::new(&base_cfg);
        state.on_enter_tab();
        state.tab = DashboardTab::Appearance;
        state.set_backend_status(winrt_active_status);
        let img = render_dashboard_card(
            &mut dash_renderer,
            &state,
            &base_cfg,
            &base_cfg,
            args.hmd_res,
            args.upscale,
        );
        push_card(
            "dashboard-appearance-winrt.png",
            "dashboard",
            "Dashboard — Appearance (WinRT Active)",
            "Appearance & Behavior tab with Developer Mode ON and all three Listener Backend modes selectable.",
            img,
        )?;
    }

    if wanted(only, "dashboard-appearance-wpndb-fallback.png") {
        let mut active_cfg = base_cfg.clone();
        active_cfg.behavior.listener_backend = ListenerBackendMode::WinRt;
        let mut state = DashboardState::new(&active_cfg);
        state.on_enter_tab();
        state.tab = DashboardTab::Appearance;
        state.set_backend_status(wpndb_fallback_status);
        let img = render_dashboard_card(
            &mut dash_renderer,
            &state,
            &active_cfg,
            &active_cfg,
            args.hmd_res,
            args.upscale,
        );
        push_card(
            "dashboard-appearance-wpndb-fallback.png",
            "dashboard",
            "Dashboard — Appearance (WpnDB Fallback)",
            "Zero-Developer-Mode live fallback: WinRT grayed out & non-selectable, amber Fallback: WpnDB label.",
            img,
        )?;
    }

    if wanted(only, "dashboard-appearance-toggles.png") {
        let mut active_cfg = base_cfg.clone();
        active_cfg.overlay.auto_match_hmd_ppd = false;
        active_cfg.overlay.face_viewer = false;
        active_cfg.overlay.text_scale = 1.15;
        active_cfg.overlay.opacity = 0.88;
        active_cfg.overlay.curvature = 0.28;
        active_cfg.overlay.sharpen_strength = 0.50;
        active_cfg.behavior.display_duration_ms = 8000;
        active_cfg.behavior.do_not_disturb = true;
        active_cfg.behavior.privacy_mode = PrivacyMode::HideBody;
        active_cfg.behavior.listener_backend = ListenerBackendMode::WpnDb;
        let mut state = DashboardState::new(&active_cfg);
        state.on_enter_tab();
        state.tab = DashboardTab::Appearance;
        state.set_backend_status(wpndb_active_status);
        let img = render_dashboard_card(
            &mut dash_renderer,
            &state,
            &active_cfg,
            &active_cfg,
            (base_cfg.overlay.width_px, base_cfg.overlay.height_px),
            args.upscale,
        );
        push_card(
            "dashboard-appearance-toggles.png",
            "dashboard",
            "Dashboard — Appearance (Custom Toggles)",
            "Manual resolution, DND ON, Privacy Body, Face Eyes OFF, and explicit WpnDB mode.",
            img,
        )?;
    }

    if wanted(only, "dashboard-animation-default.png") {
        let mut state = DashboardState::new(&base_cfg);
        state.on_enter_tab();
        state.tab = DashboardTab::Animation;
        state.set_backend_status(winrt_active_status);
        let img = render_dashboard_card(
            &mut dash_renderer,
            &state,
            &base_cfg,
            &base_cfg,
            args.hmd_res,
            args.upscale,
        );
        push_card(
            "dashboard-animation-default.png",
            "dashboard",
            "Dashboard — Animation (Default)",
            "Animation tab with default Fade entry, Pop exit, Fade queued transitions, and Display Duration.",
            img,
        )?;
    }

    if wanted(only, "dashboard-animation-preview-playing.png") {
        let mut staged = base_cfg.clone();
        staged.overlay.entry_animation = TransitionStyle::Pop;
        staged.overlay.exit_animation = TransitionStyle::Pop;
        staged.overlay.queued_transition = TransitionStyle::Fade;
        staged.overlay.fade_in_ms = 280;
        staged.overlay.fade_out_ms = 240;
        staged.behavior.display_duration_ms = 4000;
        let mut state = DashboardState::new(&staged);
        state.on_enter_tab();
        state.tab = DashboardTab::Animation;
        state.set_animation_preview_playing(true);
        state.set_backend_status(winrt_active_status);
        let img = render_dashboard_card(
            &mut dash_renderer,
            &state,
            &base_cfg,
            &base_cfg,
            args.hmd_res,
            args.upscale,
        );
        push_card(
            "dashboard-animation-preview-playing.png",
            "dashboard",
            "Dashboard — Animation (Playing Preview)",
            "Animation tab playing a full In -> Hold -> Out staged preview with Pop entry/exit timings.",
            img,
        )?;
    }

    if wanted(only, "dashboard-updates-default.png") {
        let mut active_cfg = base_cfg.clone();
        active_cfg.updates.enabled = true;
        active_cfg.updates.install_timing = UpdateInstallTiming::SameStartup;
        let mut state = DashboardState::new(&active_cfg);
        state.on_enter_tab();
        state.tab = DashboardTab::Updates;
        state.set_backend_status(winrt_active_status);
        let _ = state.set_update_status(UpdateStatus::UpToDate {
            latest: env!("CARGO_PKG_VERSION").to_owned(),
        });
        let img = render_dashboard_card(
            &mut dash_renderer,
            &state,
            &active_cfg,
            &active_cfg,
            args.hmd_res,
            args.upscale,
        );
        push_card(
            "dashboard-updates-default.png",
            "dashboard",
            "Dashboard — Updates (Up to Date)",
            "Updates tab with Auto-Update enabled, Same Startup timing, and verified up-to-date status.",
            img,
        )?;
    }

    if wanted(only, "dashboard-updates-available.png") {
        let mut active_cfg = base_cfg.clone();
        active_cfg.updates.enabled = true;
        active_cfg.updates.install_timing = UpdateInstallTiming::NextStartup;
        let mut state = DashboardState::new(&active_cfg);
        state.on_enter_tab();
        state.tab = DashboardTab::Updates;
        state.set_backend_status(winrt_active_status);
        let _ = state.set_update_status(UpdateStatus::Available {
            version: "0.4.1".to_owned(),
        });
        let img = render_dashboard_card(
            &mut dash_renderer,
            &state,
            &active_cfg,
            &active_cfg,
            args.hmd_res,
            args.upscale,
        );
        push_card(
            "dashboard-updates-available.png",
            "dashboard",
            "Dashboard — Updates (Update Available)",
            "Updates tab with Next Startup timing and an available release highlighting Install & Restart.",
            img,
        )?;
    }

    if wanted(only, "dashboard-updates-disabled.png") {
        let mut active_cfg = base_cfg.clone();
        active_cfg.updates.enabled = false;
        let mut state = DashboardState::new(&active_cfg);
        state.on_enter_tab();
        state.tab = DashboardTab::Updates;
        state.set_backend_status(winrt_active_status);
        let _ = state.set_update_status(UpdateStatus::Disabled);
        let img = render_dashboard_card(
            &mut dash_renderer,
            &state,
            &active_cfg,
            &active_cfg,
            args.hmd_res,
            args.upscale,
        );
        push_card(
            "dashboard-updates-disabled.png",
            "dashboard",
            "Dashboard — Updates (Disabled)",
            "Updates tab with Auto-Update turned off and Install Timing grayed out.",
            img,
        )?;
    }

    if wanted(only, "dashboard-status-save-failed.png") {
        let mut state = DashboardState::new(&base_cfg);
        state.on_enter_tab();
        state.last_save_error = true;
        state.set_backend_status(winrt_active_status);
        let img = render_dashboard_card(
            &mut dash_renderer,
            &state,
            &base_cfg,
            &base_cfg,
            args.hmd_res,
            args.upscale,
        );
        push_card(
            "dashboard-status-save-failed.png",
            "dashboard",
            "Dashboard — Save Error State",
            "Explicit Save failed — NOT saved to disk alert banner when config persistence fails.",
            img,
        )?;
    }

    // --- 3. SteamVR Dashboard Taskbar Icon ---
    if wanted(only, "steamvr-taskbar-icon.png") {
        let raw = build_dashboard_thumbnail_rgba8();
        let img = RgbaImage::from_raw(128, 128, raw).expect("valid 128x128 taskbar icon");
        let img = maybe_upscale(img, args.upscale);
        push_card(
            "steamvr-taskbar-icon.png",
            "icon",
            "SteamVR Taskbar Icon",
            "128×128 rounded slate tile displayed on the SteamVR system dashboard taskbar.",
            img,
        )?;
    }

    if args.include_sheet && !cards.is_empty() {
        let sheet = build_contact_sheet(&cards);
        let sheet_path = args.out_dir.join("gui-cards-sheet.png");
        sheet
            .save(&sheet_path)
            .map_err(|e| format!("failed to save {}: {e}", sheet_path.display()))?;
        println!(
            "  [+] {:<42} {}x{} (overview sheet)",
            "gui-cards-sheet.png",
            sheet.width(),
            sheet.height()
        );
    }

    if args.write_manifest {
        let manifest_path = args.out_dir.join("cards.json");
        write_manifest_json(&manifest_path, &cards)?;
        println!("  [+] {:<42} ({} entries)", "cards.json", cards.len());
    }

    println!(
        "\nGenerated {} GUI card(s) in {}",
        cards.len(),
        args.out_dir.display()
    );
    Ok(())
}
