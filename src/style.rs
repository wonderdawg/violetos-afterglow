//! Afterglow visual design system (warm amber on obsidian black, matching Apple TV Afterglow).
use violet::{rgb, Canvas, Color, Face, Rect};

pub const BG_BLACK: Color = rgb(0x00, 0x00, 0x00);
pub const BG_OBSIDIAN: Color = rgb(0x06, 0x07, 0x09);
pub const SURFACE: Color = rgb(0x14, 0x15, 0x1a);
pub const SURFACE_HI: Color = rgb(0x1e, 0x20, 0x28);
pub const BORDER: Color = rgb(0x2c, 0x2e, 0x38);
pub const INK: Color = rgb(0xff, 0xff, 0xff);
pub const INK_DIM: Color = rgb(0xc8, 0xc8, 0xd2);
pub const MUTED: Color = rgb(0x88, 0x8a, 0x98);
pub const AMBER: Color = rgb(0xff, 0xa1, 0x38); // AfterglowStyle.accent (1.0, 0.63, 0.22)
pub const AMBER_DARK: Color = rgb(0x3a, 0x24, 0x0d);
pub const DANGER: Color = rgb(0xe0, 0x48, 0x48);

pub const SAFE_TOP: i32 = 80;
pub const HEADER_BOT: i32 = 146;
pub const BODY_TOP: i32 = 156;
pub const TAB_TOP: i32 = 1482;
pub const BODY_BOT: i32 = 1474;

/// Optically center text vertically inside a box `[y0, y1]`.
/// Note: in `violet::text::Face`, `descent()` is NEGATIVE (e.g. -6), so
/// `ascent() + descent()` is the true net cap-height offset above baseline!
#[inline]
pub fn center_baseline(face: &Face, r: Rect) -> i32 {
    let mid_y = (r.y0 + r.y1) / 2;
    mid_y + (face.ascent() + face.descent()) / 2
}

pub fn draw_play_icon(c: &mut Canvas, cx: f32, cy: f32, half_h: f32, color: Color) {
    let w = half_h * 1.65;
    c.triangle(
        [
            [cx - w * 0.42, cy - half_h],
            [cx - w * 0.42, cy + half_h],
            [cx + w * 0.58, cy],
        ],
        color,
    );
}

pub fn draw_pause_icon(c: &mut Canvas, cx: f32, cy: f32, half_h: f32, color: Color) {
    let bar_w = (half_h * 0.52).max(4.0);
    let gap = (half_h * 0.44).max(4.0);
    let y0 = (cy - half_h).round() as i32;
    let y1 = (cy + half_h).round() as i32;
    let lx0 = (cx - gap * 0.5 - bar_w).round() as i32;
    let lx1 = (cx - gap * 0.5).round() as i32;
    let rx0 = (cx + gap * 0.5).round() as i32;
    let rx1 = (cx + gap * 0.5 + bar_w).round() as i32;
    c.round_rect(Rect::new(lx0, y0, lx1, y1), 2.5, color);
    c.round_rect(Rect::new(rx0, y0, rx1, y1), 2.5, color);
}

pub fn draw_check_icon(c: &mut Canvas, cx: f32, cy: f32, size: f32, color: Color) {
    c.line(cx - size * 0.55, cy + size * 0.05, cx - size * 0.12, cy + size * 0.48, 3.2, color);
    c.line(cx - size * 0.12, cy + size * 0.48, cx + size * 0.58, cy - size * 0.42, 3.2, color);
}

pub fn draw_plus_icon(c: &mut Canvas, cx: f32, cy: f32, half: f32, color: Color) {
    c.line(cx - half, cy, cx + half, cy, 3.0, color);
    c.line(cx, cy - half, cx, cy + half, 3.0, color);
}

pub fn panel(c: &mut Canvas, r: Rect, radius: f32, bg: Color, border: Color) {
    c.round_rect(r, radius, border);
    let inner = Rect::new(r.x0 + 1, r.y0 + 1, r.x1 - 1, r.y1 - 1);
    if inner.width() > 0 && inner.height() > 0 {
        c.round_rect(inner, (radius - 1.0).max(0.0), bg);
    }
}

pub fn pill_button(c: &mut Canvas, face: &Face, r: Rect, label: &str, bg: Color, ink: Color) {
    let rad = (r.height() as f32 * 0.5).min(28.0);
    c.round_rect(r, rad, bg);
    let base = center_baseline(face, r);
    face.centered(c, label, r.x0, r.x1, base, ink);
}

pub fn pill_button_with_play(
    c: &mut Canvas,
    face: &Face,
    r: Rect,
    label: &str,
    bg: Color,
    ink: Color,
) {
    let rad = (r.height() as f32 * 0.5).min(28.0);
    c.round_rect(r, rad, bg);
    let tw = face.width(label);
    let icon_w = 24;
    let total = icon_w + tw;
    let start_x = r.x0 + (r.width() - total) / 2;
    let mid_y = (r.y0 + r.y1) as f32 * 0.5;
    draw_play_icon(c, start_x as f32 + 7.0, mid_y, 9.0, ink);
    face.draw(c, label, start_x + icon_w, center_baseline(face, r), ink);
}

pub fn pill_button_with_pause(
    c: &mut Canvas,
    face: &Face,
    r: Rect,
    label: &str,
    bg: Color,
    ink: Color,
) {
    let rad = (r.height() as f32 * 0.5).min(28.0);
    c.round_rect(r, rad, bg);
    let tw = face.width(label);
    let icon_w = 24;
    let total = icon_w + tw;
    let start_x = r.x0 + (r.width() - total) / 2;
    let mid_y = (r.y0 + r.y1) as f32 * 0.5;
    draw_pause_icon(c, start_x as f32 + 7.0, mid_y, 9.0, ink);
    face.draw(c, label, start_x + icon_w, center_baseline(face, r), ink);
}

pub fn outline_pill(
    c: &mut Canvas,
    face: &Face,
    r: Rect,
    label: &str,
    bg: Color,
    border: Color,
    ink: Color,
) {
    let rad = (r.height() as f32 * 0.5).min(28.0);
    panel(c, r, rad, bg, border);
    let base = center_baseline(face, r);
    face.centered(c, label, r.x0, r.x1, base, ink);
}

pub fn outline_pill_with_icon(
    c: &mut Canvas,
    face: &Face,
    r: Rect,
    label: &str,
    checked: bool,
    bg: Color,
    border: Color,
    ink: Color,
) {
    let rad = (r.height() as f32 * 0.5).min(28.0);
    panel(c, r, rad, bg, border);
    let tw = face.width(label);
    let icon_w = 26;
    let total = icon_w + tw;
    let start_x = r.x0 + (r.width() - total) / 2;
    let mid_y = (r.y0 + r.y1) as f32 * 0.5;
    if checked {
        draw_check_icon(c, start_x as f32 + 8.0, mid_y, 14.0, ink);
    } else {
        draw_plus_icon(c, start_x as f32 + 8.0, mid_y, 8.0, ink);
    }
    face.draw(c, label, start_x + icon_w, center_baseline(face, r), ink);
}

/// Fast integer vertical gradient darkening (zero floats in inner x loop).
pub fn darken_gradient(c: &mut Canvas, r: Rect, top_alpha: f32, bot_alpha: f32) {
    let bounds = c.bounds();
    let x0 = r.x0.max(bounds.x0) as usize;
    let x1 = r.x1.min(bounds.x1) as usize;
    let y0 = r.y0.max(bounds.y0);
    let y1 = r.y1.min(bounds.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let h = (r.y1 - r.y0).max(1) as f32;
    let w = c.w;
    for y in y0..y1 {
        let t = (y - r.y0) as f32 / h;
        let a = (top_alpha + (bot_alpha - top_alpha) * t).clamp(0.0, 1.0);
        let keep = ((1.0 - a) * 256.0) as u32;
        if keep >= 255 {
            continue;
        }
        let row = y as usize * w;
        let slice = &mut c.px[row + x0..row + x1];
        if keep == 0 {
            slice.fill(BG_BLACK);
        } else {
            for p in slice.iter_mut() {
                let c0 = *p;
                let rb = (((c0 & 0x00ff_00ff) * keep) >> 8) & 0x00ff_00ff;
                let g = (((c0 & 0x0000_ff00) * keep) >> 8) & 0x0000_ff00;
                *p = 0xff00_0000 | rb | g;
            }
        }
    }
}

/// Truncate a string with "…" to fit within `max_w` pixels.
pub fn truncate(face: &Face, text: &str, max_w: i32) -> String {
    if face.width(text) <= max_w {
        return text.to_string();
    }
    let mut out = String::new();
    for ch in text.chars() {
        let mut cand = out.clone();
        cand.push(ch);
        cand.push('…');
        if face.width(&cand) > max_w {
            break;
        }
        out.push(ch);
    }
    out.push('…');
    out
}

/// Word-wrap text into at most `max_lines` lines fitting `max_w` pixels.
pub fn wrap_lines(face: &Face, text: &str, max_w: i32, max_lines: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if face.width(&cand) <= max_w {
            cur = cand;
        } else {
            if !cur.is_empty() {
                lines.push(cur);
                if lines.len() >= max_lines {
                    if let Some(last) = lines.last_mut() {
                        *last = truncate(face, &format!("{last}…"), max_w);
                    }
                    return lines;
                }
            }
            cur = word.to_string();
        }
    }
    if !cur.is_empty() && lines.len() < max_lines {
        lines.push(cur);
    }
    lines
}

pub fn format_time(secs: u32) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}
