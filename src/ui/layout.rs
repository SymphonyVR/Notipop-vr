use std::fmt::Write as _;
use std::time::SystemTime;

/// Integer pixel rectangle inside the offscreen notification render target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Resolved layout geometry for one notification card at a given target resolution.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CardLayout {
    pub target_w: u32,
    pub target_h: u32,
    pub card: PixelRect,
    pub corner_radius: f32,
    pub accent_bar: PixelRect,
    pub icon_box: PixelRect,
    pub icon_image: PixelRect,
    pub app_name: PixelRect,
    pub timestamp: PixelRect,
    pub title: PixelRect,
    pub body_line1: PixelRect,
    pub body_line2: PixelRect,
    pub font_app_name: f32,
    pub font_timestamp: f32,
    pub font_title: f32,
    pub font_body: f32,
    pub font_monogram: f32,
    pub max_app_cells: usize,
    pub max_title_cells: usize,
    pub max_body_cells: usize,
}

impl CardLayout {
    /// Compute proportional, VR-accessible layout metrics for `(target_w, target_h)`.
    ///
    /// Anchored to the `1024 × 320` (`3.2:1`) accessible baseline so at default physical
    /// placement (`0.56 m` at `1.15 m`, `8.7°` tall) title glyphs span `~1.47°` and body
    /// glyphs span `~1.14°` (passing the `>= 1.0°` comfortable VR reading threshold).
    /// Bounded by BOTH width and height so every valid aspect ratio (`256..=2048` x `96..=1024`)
    /// keeps all elements strictly inside `card` without overlap or out-of-bounds coordinates.
    pub fn compute(
        target_w: u32,
        target_h: u32,
        requested_corner_radius: f32,
        requested_text_scale: f32,
    ) -> Self {
        let target_w = target_w.clamp(256, 2048);
        let target_h = target_h.clamp(96, 1024);
        let text_scale = if requested_text_scale.is_finite() {
            requested_text_scale.clamp(0.8, 1.5)
        } else {
            1.0
        };

        // Scale proportionally to 1024x320 while respecting narrow aspect ratios (e.g. 256x1024, 512x512).
        let s = (target_h as f32 / 320.0)
            .min(target_w as f32 / 640.0)
            .clamp(0.30, 4.0);
        let px = |v: f32| -> u32 { (v * s).round().max(1.0) as u32 };

        let margin = px(4.0).min(target_w / 16).min(target_h / 16);
        let card_x = margin;
        let card_y = margin;
        let card_w = target_w.saturating_sub(margin * 2).max(16);
        let card_h = target_h.saturating_sub(margin * 2).max(16);

        let max_radius = (card_w.min(card_h) as f32) * 0.5;
        let corner_radius = if requested_corner_radius.is_finite() {
            requested_corner_radius.clamp(0.0, max_radius)
        } else {
            26.0_f32.min(max_radius)
        };

        let accent_w = px(8.0).min(card_w / 24).max(2);
        let accent_pad_y = px(28.0).min(card_h / 4);
        let accent_bar = PixelRect {
            x: card_x + px(16.0).min(card_w / 12),
            y: card_y + accent_pad_y,
            w: accent_w,
            h: card_h.saturating_sub(accent_pad_y * 2).max(8),
        };

        let icon_gap_left = px(20.0).min(card_w / 12);
        let icon_max_w = card_w / 4;
        let icon_max_h = card_h.saturating_sub(px(36.0).min(card_h / 3));
        let icon_box_size = px(184.0).min(icon_max_w).min(icon_max_h).max(24);
        let icon_box = PixelRect {
            x: accent_bar.x + accent_bar.w + icon_gap_left,
            y: card_y + (card_h.saturating_sub(icon_box_size)) / 2,
            w: icon_box_size,
            h: icon_box_size,
        };
        let icon_inset = px(6.0).min(icon_box_size / 12);
        let icon_image = PixelRect {
            x: icon_box.x + icon_inset,
            y: icon_box.y + icon_inset,
            w: icon_box.w.saturating_sub(icon_inset * 2).max(12),
            h: icon_box.h.saturating_sub(icon_inset * 2).max(12),
        };

        let text_gap_left = px(24.0).min(card_w / 12);
        let right_pad = px(24.0).min(card_w / 10);
        let text_x = (icon_box.x + icon_box.w + text_gap_left).min(card_x + card_w - 16);
        let text_w = (card_x + card_w)
            .saturating_sub(text_x)
            .saturating_sub(right_pad)
            .max(16);

        // Vertically center the 4-row accessible text stack inside `card_h`.
        let stack_h = px(262.0).min(card_h.saturating_sub(px(24.0)));
        let stack_top = card_y + (card_h.saturating_sub(stack_h)) / 2;

        let header_h = px(46.0).min(stack_h / 5).max(14);
        let header_gap = px(12.0).min(text_w / 8);
        let timestamp_w = px(170.0).min(text_w / 3);
        let app_name_w = text_w
            .saturating_sub(timestamp_w)
            .saturating_sub(header_gap)
            .max(12);

        let app_name = PixelRect {
            x: text_x,
            y: stack_top,
            w: app_name_w,
            h: header_h,
        };
        let timestamp = PixelRect {
            x: text_x + text_w.saturating_sub(timestamp_w),
            y: stack_top,
            w: timestamp_w,
            h: header_h,
        };

        let title_h = px(66.0).min(stack_h / 4).max(16);
        let title = PixelRect {
            x: text_x,
            y: stack_top + px(52.0).min(stack_h / 4),
            w: text_w,
            h: title_h,
        };

        let body_h = px(54.0).min(stack_h / 4).max(14);
        let body_line1 = PixelRect {
            x: text_x,
            y: stack_top + px(136.0).min(stack_h / 2),
            w: text_w,
            h: body_h,
        };
        let body_line2 = PixelRect {
            x: text_x,
            y: (body_line1.y + px(58.0).min(stack_h / 4))
                .min(card_y + card_h.saturating_sub(body_h)),
            w: text_w,
            h: body_h,
        };

        // Scale accessible typography cleanly while preventing vertical overflow into neighbor rows.
        let font_app_name = (36.0 * s * text_scale)
            .min(header_h as f32 * 0.92)
            .clamp(11.0, 96.0);
        let font_timestamp = (32.0 * s * text_scale)
            .min(header_h as f32 * 0.88)
            .clamp(10.0, 88.0);
        let font_title = (54.0 * s * text_scale)
            .min(title_h as f32 * 0.92)
            .clamp(14.0, 128.0);
        let font_body = (42.0 * s * text_scale)
            .min(body_h as f32 * 0.92)
            .clamp(11.0, 108.0);
        let font_monogram = (88.0 * s)
            .min(icon_box_size as f32 * 0.56)
            .clamp(14.0, 144.0);

        // Conservative visual cell capacities so wide proportional glyphs ('W', 'M', CJK)
        // stay cleanly inside each column without bleeding into neighbors or card borders.
        let cells_for = |w: u32, font_px: f32, factor: f32| -> usize {
            ((w as f32) / (font_px * factor)).floor().max(1.0) as usize
        };

        Self {
            target_w,
            target_h,
            card: PixelRect {
                x: card_x,
                y: card_y,
                w: card_w,
                h: card_h,
            },
            corner_radius,
            accent_bar,
            icon_box,
            icon_image,
            app_name,
            timestamp,
            title,
            body_line1,
            body_line2,
            font_app_name,
            font_timestamp,
            font_title,
            font_body,
            font_monogram,
            max_app_cells: cells_for(app_name.w, font_app_name, 0.62),
            max_title_cells: cells_for(title.w, font_title, 0.62),
            max_body_cells: cells_for(body_line1.w, font_body, 0.52),
        }
    }
}

/// Approximate visual advance width in narrow-character cells for Unicode wrapping.
#[inline]
pub fn char_display_cells(ch: char) -> usize {
    let cp = ch as u32;
    // Combining diacritics, variation selectors, and ZWJ take 0 horizontal advance cells.
    if is_zero_width_char(ch) {
        return 0;
    }
    // East Asian Wide / Fullwidth / CJK / Hangul / Kana / BMP Dingbats+Misc Symbols / Emoji.
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x231A..=0x23FA
            | 0x2600..=0x27BF
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFF
    ) {
        return 2;
    }
    1
}

#[inline]
fn is_zero_width_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200D
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
    )
}

/// Wrap `text` into at most `max_lines` visual lines, reusing `out` storage and existing
/// `String` capacities to avoid steady-state heap allocations.
///
/// Returns the number of populated lines (`<= max_lines`).
pub fn wrap_text_lines_into(
    text: &str,
    max_cells: usize,
    max_lines: usize,
    out: &mut Vec<String>,
) -> usize {
    if max_lines == 0 || max_cells == 0 {
        return 0;
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }

    if out.len() < max_lines {
        out.resize_with(max_lines, || String::with_capacity(64));
    }
    for slot in out.iter_mut().take(max_lines) {
        slot.clear();
    }

    let mut line_idx = 0usize;
    let mut current_cells = 0usize;
    let mut truncated = false;

    for raw_line in trimmed.split('\n') {
        let raw_line = raw_line.trim();
        if raw_line.is_empty() {
            continue;
        }
        if !out[line_idx].is_empty() {
            line_idx += 1;
            current_cells = 0;
            if line_idx >= max_lines {
                truncated = true;
                break;
            }
        }

        for word in raw_line.split_whitespace() {
            let word_cells: usize = word.chars().map(char_display_cells).sum();
            let space_cells = usize::from(!out[line_idx].is_empty());

            if current_cells + space_cells + word_cells <= max_cells {
                if !out[line_idx].is_empty() {
                    out[line_idx].push(' ');
                    current_cells += 1;
                }
                out[line_idx].push_str(word);
                current_cells += word_cells;
                continue;
            }

            if !out[line_idx].is_empty() {
                if line_idx + 1 >= max_lines {
                    if current_cells + 1 < max_cells {
                        out[line_idx].push(' ');
                        current_cells += 1;
                        append_fitting_prefix(
                            &mut out[line_idx],
                            &mut current_cells,
                            word,
                            max_cells.saturating_sub(1),
                        );
                    }
                    truncated = true;
                    break;
                }
                line_idx += 1;
                current_cells = 0;
            }

            if word_cells <= max_cells {
                out[line_idx].push_str(word);
                current_cells = word_cells;
            } else {
                let mut iter = word.chars().peekable();
                while iter.peek().is_some() {
                    let is_last_line = line_idx + 1 >= max_lines;
                    let limit = if is_last_line {
                        max_cells.saturating_sub(1)
                    } else {
                        max_cells
                    };
                    let mut progressed = false;
                    while let Some(&ch) = iter.peek() {
                        let c = char_display_cells(ch);
                        if current_cells + c > limit && progressed {
                            break;
                        }
                        if current_cells + c > max_cells && !progressed {
                            break;
                        }
                        out[line_idx].push(ch);
                        current_cells += c;
                        iter.next();
                        progressed = true;
                    }
                    if iter.peek().is_some() {
                        if is_last_line {
                            truncated = true;
                            break;
                        }
                        line_idx += 1;
                        current_cells = 0;
                    } else {
                        break;
                    }
                }
                if truncated {
                    break;
                }
            }
        }
        if truncated {
            break;
        }
    }

    let used = if line_idx >= max_lines {
        max_lines
    } else if !out[line_idx].is_empty() {
        line_idx + 1
    } else {
        line_idx
    };

    if truncated && used > 0 {
        append_ellipsis_within(&mut out[used - 1], max_cells);
    }

    used
}

/// Convenience allocating wrapper around [`wrap_text_lines_into`].
pub fn wrap_text_lines(text: &str, max_cells: usize, max_lines: usize) -> Vec<String> {
    let mut buf = Vec::with_capacity(max_lines);
    let used = wrap_text_lines_into(text, max_cells, max_lines, &mut buf);
    buf.truncate(used);
    buf
}

fn append_fitting_prefix(dst: &mut String, dst_cells: &mut usize, word: &str, max_cells: usize) {
    for ch in word.chars() {
        let c = char_display_cells(ch);
        if *dst_cells + c > max_cells {
            break;
        }
        dst.push(ch);
        *dst_cells += c;
    }
}

fn append_ellipsis_within(line: &mut String, max_cells: usize) {
    trim_trailing_joiners_and_spaces(line);
    let mut cells: usize = line.chars().map(char_display_cells).sum();
    while cells + 1 > max_cells {
        let Some(removed) = line.pop() else {
            break;
        };
        cells = cells.saturating_sub(char_display_cells(removed));
        trim_trailing_joiners_and_spaces(line);
    }
    if !line.ends_with('…') {
        line.push('…');
    }
}

fn trim_trailing_joiners_and_spaces(line: &mut String) {
    while let Some(last) = line.chars().next_back() {
        if last == ' ' || is_zero_width_char(last) {
            line.pop();
        } else {
            break;
        }
    }
}

/// Format a concise relative timestamp string into a reusable caller buffer (zero allocations).
pub fn format_relative_age_into(created_at: SystemTime, now: SystemTime, out: &mut String) {
    out.clear();
    let Ok(elapsed) = now.duration_since(created_at) else {
        out.push_str("Now");
        return;
    };
    let secs = elapsed.as_secs();
    if secs < 45 {
        out.push_str("Now");
    } else if secs < 3_600 {
        let _ = write!(out, "{}m ago", (secs / 60).max(1));
    } else if secs < 86_400 {
        let _ = write!(out, "{}h ago", secs / 3_600);
    } else {
        let _ = write!(out, "{}d ago", secs / 86_400);
    }
}

/// Convenience allocating wrapper around [`format_relative_age_into`].
pub fn format_relative_age(created_at: SystemTime, now: SystemTime) -> String {
    let mut out = String::with_capacity(12);
    format_relative_age_into(created_at, now, &mut out);
    out
}

/// Deterministic linear RGB accent color derived from an application identifier (zero allocations).
pub fn app_accent_linear(app_id: &str) -> [f32; 4] {
    if contains_ascii_icase(app_id, b"discord") {
        return [0.11, 0.14, 0.86, 1.0];
    }
    if contains_ascii_icase(app_id, b"steam") {
        return [0.06, 0.36, 0.72, 1.0];
    }
    if contains_ascii_icase(app_id, b"slack") {
        return [0.48, 0.10, 0.44, 1.0];
    }
    if contains_ascii_icase(app_id, b"mail") || contains_ascii_icase(app_id, b"outlook") {
        return [0.04, 0.32, 0.80, 1.0];
    }

    const PALETTE: [[f32; 4]; 6] = [
        [0.10, 0.44, 0.90, 1.0],
        [0.06, 0.58, 0.46, 1.0],
        [0.44, 0.22, 0.88, 1.0],
        [0.86, 0.34, 0.08, 1.0],
        [0.82, 0.14, 0.38, 1.0],
        [0.08, 0.56, 0.70, 1.0],
    ];
    let mut h: u32 = 2166136261;
    for &b in app_id.as_bytes() {
        h ^= u32::from(b.to_ascii_lowercase());
        h = h.wrapping_mul(16777619);
    }
    PALETTE[(h as usize) % PALETTE.len()]
}

fn contains_ascii_icase(haystack: &str, needle_lower: &[u8]) -> bool {
    let bytes = haystack.as_bytes();
    if needle_lower.is_empty() || bytes.len() < needle_lower.len() {
        return false;
    }
    bytes
        .windows(needle_lower.len())
        .any(|w| w.iter().zip(needle_lower).all(|(&a, &b)| a.to_ascii_lowercase() == b))
}

/// Write a clean uppercase fallback monogram into a reusable caller buffer (zero allocations).
pub fn app_monogram_into(app_name: &str, out: &mut String) {
    out.clear();
    if let Some(ch) = app_name.chars().find(|c| c.is_alphanumeric()) {
        for upper in ch.to_uppercase() {
            out.push(upper);
        }
    } else {
        out.push('N');
    }
}

/// Convenience allocating wrapper around [`app_monogram_into`].
pub fn app_monogram(app_name: &str) -> String {
    let mut out = String::with_capacity(4);
    app_monogram_into(app_name, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_text_handles_long_cjk_and_emoji_without_panic() {
        let cjk = "今日はVRで一緒に遊びませんか？新しいワールドが開きました！🎉🚀✨";
        let lines = wrap_text_lines(cjk, 20, 2);
        assert_eq!(lines.len(), 2);
        for line in &lines {
            let cells: usize = line.chars().map(char_display_cells).sum();
            assert!(cells <= 20, "line exceeded cell cap: {line} ({cells})");
        }
        assert!(lines[1].ends_with('…'));
    }

    #[test]
    fn wrap_text_trims_trailing_zwj_before_ellipsis() {
        let family = "Hello 👨‍👩‍👧‍👦👨‍👩‍👧‍👦";
        let lines = wrap_text_lines(family, 10, 1);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].ends_with('…'));
        assert!(!lines[0].ends_with("\u{200D}…"));
    }

    #[test]
    fn wrap_text_preserves_short_messages_cleanly() {
        let lines = wrap_text_lines("Are you joining us in VR tonight?", 42, 2);
        assert_eq!(lines, vec!["Are you joining us in VR tonight?"]);
    }

    #[test]
    fn layout_stays_within_bounds_for_extreme_aspect_ratios() {
        for text_scale in [0.8_f32, 1.0, 1.5] {
            for (w, h) in [
                (256, 96),
                (256, 1024),
                (512, 512),
                (640, 200),
                (1024, 320),
                (2048, 1024),
            ] {
                let layout = CardLayout::compute(w, h, 26.0, text_scale);
                let card_r = layout.card.x + layout.card.w;
                let card_b = layout.card.y + layout.card.h;
                for r in [
                    layout.accent_bar,
                    layout.icon_box,
                    layout.icon_image,
                    layout.app_name,
                    layout.timestamp,
                    layout.title,
                    layout.body_line1,
                    layout.body_line2,
                ] {
                    assert!(
                        r.x + r.w <= card_r && r.y + r.h <= card_b,
                        "rect {r:?} overflowed card {:?} at {w}x{h} (scale={text_scale})",
                        layout.card
                    );
                }
                assert!(
                    layout.app_name.x + layout.app_name.w <= layout.timestamp.x,
                    "app_name overlapped timestamp at {w}x{h}"
                );
            }
        }
    }

    #[test]
    fn default_vr_layout_meets_comfortable_accessibility_angular_height() {
        let cfg = crate::config::OverlayConfig::default();
        let layout = CardLayout::compute(
            cfg.width_px,
            cfg.height_px,
            cfg.corner_radius_px,
            cfg.text_scale,
        );
        let [px, py, pz] = cfg.position_meters;
        let dist = (px * px + py * py + pz * pz).sqrt();
        let phys_h = cfg.physical_width_meters * (cfg.height_px as f32 / cfg.width_px as f32);
        let card_vertical_deg = 2.0 * (phys_h / (2.0 * dist)).atan().to_degrees();
        let title_deg = (layout.font_title / cfg.height_px as f32) * card_vertical_deg;
        let body_deg = (layout.font_body / cfg.height_px as f32) * card_vertical_deg;
        assert!(
            title_deg >= 1.4,
            "title angular height {title_deg:.2}° below 1.4° VR accessibility target"
        );
        assert!(
            body_deg >= 1.0,
            "body angular height {body_deg:.2}° below 1.0° VR accessibility target"
        );
        assert!(
            layout.icon_image.w >= 160 && layout.icon_image.h >= 160,
            "default icon image rect {:?} is too small for comfortable VR recognition",
            layout.icon_image
        );
    }
}
