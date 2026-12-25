use crate::theme::*;
use audio_core::ChannelId;
use egui::{
    pos2, vec2, Align2, Color32, CornerRadius, FontId, Painter, Rect, Response, Sense, Stroke, Ui,
};
use std::ops::RangeInclusive;

/// Smooth macOS-style pill toggle switch (Apple Green/Blue when ON, refined slate when OFF).
pub fn apple_toggle(ui: &mut Ui, on: &mut bool, enabled: bool) -> Response {
    let desired = vec2(38.0, 22.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(desired, sense);

    if enabled && resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }

    if ui.is_rect_visible(rect) {
        let anim = ui.ctx().animate_bool_responsive(resp.id, *on);
        let off_bg = Color32::from_rgb(50, 53, 62);
        let on_bg = ACCENT_BLUE;
        let bg = if !enabled {
            Color32::from_rgb(38, 40, 48)
        } else {
            lerp_color(off_bg, on_bg, anim)
        };

        let r = rect.height() * 0.5;
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(r as u8), bg);
        if !*on || !enabled {
            p.rect_stroke(
                rect,
                CornerRadius::same(r as u8),
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 14)),
                egui::StrokeKind::Inside,
            );
        }

        let thumb_x = egui::lerp((rect.left() + r)..=(rect.right() - r), anim);
        let thumb_r = r - 2.4;
        // Subtle drop shadow under thumb
        p.circle_filled(
            pos2(thumb_x, rect.center().y + 1.0),
            thumb_r,
            Color32::from_black_alpha(65),
        );
        p.circle_filled(
            pos2(thumb_x, rect.center().y),
            thumb_r,
            if enabled {
                Color32::WHITE
            } else {
                Color32::from_rgb(130, 136, 148)
            },
        );
    }

    resp
}

/// Clean Apple Control-Center horizontal slider with smooth circular knob and subtle active fill.
pub fn apple_slider(
    ui: &mut Ui,
    value: &mut f32,
    range: RangeInclusive<f32>,
    accent: Color32,
    enabled: bool,
    width: f32,
) -> Response {
    let desired = vec2(width.max(60.0), 22.0);
    let sense = if enabled {
        Sense::click_and_drag()
    } else {
        Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(desired, sense);

    let min = *range.start();
    let max = *range.end();
    let span = (max - min).max(1e-6);
    let knob_r = 7.5_f32;
    let left_x = rect.left() + knob_r;
    let right_x = rect.right() - knob_r;

    if enabled && (resp.dragged() || resp.clicked()) {
        if let Some(pos) = resp.interact_pointer_pos() {
            let t = ((pos.x - left_x) / (right_x - left_x).max(1.0)).clamp(0.0, 1.0);
            let next = min + t * span;
            if !value.is_finite() || (*value - next).abs() > 1e-5 {
                *value = next;
                resp.mark_changed();
            }
        }
    }

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let safe_val = if value.is_finite() { *value } else { min };
        let t = ((safe_val - min) / span).clamp(0.0, 1.0);
        let cy = rect.center().y;
        let track_h = 4.0;

        let track_rect = Rect::from_min_max(
            pos2(rect.left() + 2.0, cy - track_h * 0.5),
            pos2(rect.right() - 2.0, cy + track_h * 0.5),
        );
        p.rect_filled(
            track_rect,
            CornerRadius::same(2),
            Color32::from_rgb(44, 47, 56),
        );

        let knob_x = egui::lerp(left_x..=right_x, t);

        if enabled {
            let fill_rect =
                Rect::from_min_max(track_rect.left_top(), pos2(knob_x, track_rect.bottom()));
            p.rect_filled(fill_rect, CornerRadius::same(2), accent);
        }

        // Tactile circular Apple knob with subtle shadow & hover expansion
        let active_r = if enabled && (resp.hovered() || resp.dragged()) {
            knob_r + 0.8
        } else {
            knob_r
        };
        p.circle_filled(
            pos2(knob_x, cy + 1.2),
            active_r,
            Color32::from_black_alpha(95),
        );
        p.circle_filled(
            pos2(knob_x, cy),
            active_r,
            if enabled {
                Color32::from_rgb(248, 249, 252)
            } else {
                Color32::from_rgb(108, 114, 126)
            },
        );
        p.circle_stroke(
            pos2(knob_x, cy),
            active_r,
            Stroke::new(0.8_f32, Color32::from_black_alpha(40)),
        );
    }

    resp
}

/// Refined Apple Pro Audio / macOS vertical fader with soft VU meter glow and pill thumb.
pub fn apple_vertical_fader(
    ui: &mut Ui,
    value: &mut f32,
    peak: f32,
    accent: Color32,
    muted: bool,
    width: f32,
    height: f32,
) -> Response {
    let desired = vec2(width, height.max(120.0));
    let (rect, mut resp) = ui.allocate_exact_size(desired, Sense::click_and_drag());

    let pad_y = 11.0;
    let top_y = rect.top() + pad_y;
    let bot_y = rect.bottom() - pad_y;
    let usable_h = (bot_y - top_y).max(1.0);

    if resp.double_clicked() {
        *value = 1.0;
        resp.mark_changed();
    } else if resp.dragged() || resp.clicked() {
        if let Some(pos) = resp.interact_pointer_pos() {
            let t = (1.0 - (pos.y - top_y) / usable_h).clamp(0.0, 1.0);
            let snapped = (t * 100.0).round() / 100.0;
            if !value.is_finite() || (*value - snapped).abs() > 1e-4 {
                *value = snapped;
                resp.mark_changed();
            }
        }
    }

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let cx = rect.center().x;

        // Recessed smooth track groove
        let track_rect = Rect::from_min_max(pos2(cx - 3.0, top_y), pos2(cx + 3.0, bot_y));
        p.rect_filled(track_rect, CornerRadius::same(3), BG_TRACK);
        p.rect_stroke(
            track_rect,
            CornerRadius::same(3),
            Stroke::new(0.8_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 10)),
            egui::StrokeKind::Inside,
        );

        let val_t = if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let thumb_y = egui::lerp(bot_y..=top_y, val_t);

        // Soft neutral/accent volume fill
        let fill_color = if muted {
            Color32::from_rgba_unmultiplied(100, 106, 120, 65)
        } else {
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 85)
        };
        p.rect_filled(
            Rect::from_min_max(pos2(cx - 3.0, thumb_y), pos2(cx + 3.0, bot_y)),
            CornerRadius::same(3),
            fill_color,
        );

        // Live peak meter smoothly glowing inside the track
        let safe_peak = if peak.is_finite() {
            peak.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if !muted && safe_peak > 0.005 {
            let pk_y = egui::lerp(bot_y..=top_y, safe_peak);
            p.rect_filled(
                Rect::from_min_max(pos2(cx - 1.5, pk_y), pos2(cx + 1.5, bot_y)),
                CornerRadius::same(2),
                accent,
            );
        }

        // Tactile Apple pill thumb (clean white capsule with soft shadow & subtle grip line)
        let knob_w = if width < 32.0 { 20.0 } else { 24.0 };
        let knob_h = 14.0;
        let shadow_rect = Rect::from_center_size(pos2(cx, thumb_y + 1.5), vec2(knob_w, knob_h));
        p.rect_filled(
            shadow_rect,
            CornerRadius::same(7),
            Color32::from_black_alpha(110),
        );

        let thumb_rect = Rect::from_center_size(pos2(cx, thumb_y), vec2(knob_w, knob_h));
        let thumb_bg = if muted {
            Color32::from_rgb(138, 144, 156)
        } else if resp.hovered() || resp.dragged() {
            Color32::WHITE
        } else {
            Color32::from_rgb(240, 242, 247)
        };
        p.rect_filled(thumb_rect, CornerRadius::same(7), thumb_bg);
        p.rect_stroke(
            thumb_rect,
            CornerRadius::same(7),
            Stroke::new(0.8_f32, Color32::from_black_alpha(40)),
            egui::StrokeKind::Inside,
        );

        // Hairline grip accent in center
        let line_col = if muted {
            Color32::from_rgb(92, 97, 108)
        } else {
            Color32::from_rgb(180, 186, 198)
        };
        p.line_segment(
            [pos2(cx - 4.5, thumb_y), pos2(cx + 4.5, thumb_y)],
            Stroke::new(1.5_f32, line_col),
        );
    }

    resp
}

/// Subtle tabular numeric readout pill (no harsh boxes).
pub fn value_pill(ui: &mut Ui, text: &str, min_width: f32) {
    let desired = vec2(min_width, 22.0);
    let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(6), BG_WELL);
        p.rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0_f32, BORDER_HAIRLINE),
            egui::StrokeKind::Inside,
        );
        p.text(
            rect.center(),
            Align2::CENTER_CENTER,
            text,
            FontId::monospace(10.8),
            TEXT_SECONDARY,
        );
    }
}

/// Clean macOS-style Mute pill button.
pub fn apple_mute_button(ui: &mut Ui, muted: bool, compact: bool) -> Response {
    let size = if compact {
        vec2(28.0, 24.0)
    } else {
        vec2(38.0, 26.0)
    };
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if muted {
            Color32::from_rgba_unmultiplied(255, 69, 58, 42)
        } else if resp.hovered() {
            Color32::from_rgb(46, 49, 58)
        } else {
            Color32::from_rgb(34, 36, 43)
        };
        let border = if muted {
            Color32::from_rgba_unmultiplied(255, 69, 58, 140)
        } else {
            BORDER_SUBTLE
        };
        p.rect_filled(rect, CornerRadius::same(7), bg);
        p.rect_stroke(
            rect,
            CornerRadius::same(7),
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );

        let fg = if muted {
            Color32::from_rgb(255, 118, 110)
        } else if resp.hovered() {
            Color32::WHITE
        } else {
            TEXT_SECONDARY
        };
        draw_speaker_icon(p, rect.center(), fg, muted);
    }
    resp
}

pub fn draw_speaker_icon(p: &Painter, c: egui::Pos2, color: Color32, muted: bool) {
    let s = Stroke::new(1.4_f32, color);
    p.rect_filled(
        Rect::from_center_size(pos2(c.x - 4.0, c.y), vec2(2.8, 4.6)),
        CornerRadius::same(1),
        color,
    );
    p.add(egui::Shape::convex_polygon(
        vec![
            pos2(c.x - 2.6, c.y - 2.3),
            pos2(c.x + 0.8, c.y - 5.2),
            pos2(c.x + 0.8, c.y + 5.2),
            pos2(c.x - 2.6, c.y + 2.3),
        ],
        color,
        Stroke::NONE,
    ));
    if muted {
        p.line_segment([pos2(c.x + 2.8, c.y - 2.8), pos2(c.x + 6.6, c.y + 2.8)], s);
        p.line_segment([pos2(c.x + 6.6, c.y - 2.8), pos2(c.x + 2.8, c.y + 2.8)], s);
    } else {
        p.line_segment([pos2(c.x + 3.2, c.y - 2.2), pos2(c.x + 4.2, c.y)], s);
        p.line_segment([pos2(c.x + 4.2, c.y), pos2(c.x + 3.2, c.y + 2.2)], s);
        p.line_segment([pos2(c.x + 5.6, c.y - 3.8), pos2(c.x + 6.8, c.y)], s);
        p.line_segment([pos2(c.x + 6.8, c.y), pos2(c.x + 5.6, c.y + 3.8)], s);
    }
}

/// Minimal SF-Symbols-inspired vector channel icons.
pub fn draw_channel_icon(p: &Painter, c: egui::Pos2, ch: ChannelId, color: Color32) {
    let s = Stroke::new(1.4_f32, color);
    match ch {
        ChannelId::Master => {
            for (dx, ky) in [(-4.2, -2.0), (0.0, 2.2), (4.2, -0.8)] {
                p.line_segment([pos2(c.x + dx, c.y - 5.5), pos2(c.x + dx, c.y + 5.5)], s);
                p.circle_filled(pos2(c.x + dx, c.y + ky), 1.8, color);
            }
        }
        ChannelId::Game => {
            let r = Rect::from_center_size(c, vec2(14.0, 9.0));
            p.rect_stroke(r, CornerRadius::same(4), s, egui::StrokeKind::Inside);
            p.line_segment([pos2(c.x - 4.2, c.y), pos2(c.x - 1.4, c.y)], s);
            p.line_segment([pos2(c.x - 2.8, c.y - 1.4), pos2(c.x - 2.8, c.y + 1.4)], s);
            p.circle_filled(pos2(c.x + 2.3, c.y - 1.1), 1.0, color);
            p.circle_filled(pos2(c.x + 4.2, c.y + 1.1), 1.0, color);
        }
        ChannelId::Chat => {
            let r = Rect::from_center_size(pos2(c.x, c.y - 0.8), vec2(13.5, 9.5));
            p.rect_stroke(r, CornerRadius::same(3), s, egui::StrokeKind::Inside);
            p.line_segment([pos2(c.x - 2.8, c.y - 2.2), pos2(c.x - 2.8, c.y + 0.6)], s);
            p.line_segment([pos2(c.x, c.y - 3.2), pos2(c.x, c.y + 1.6)], s);
            p.line_segment([pos2(c.x + 2.8, c.y - 1.8), pos2(c.x + 2.8, c.y + 0.6)], s);
        }
        ChannelId::Media => {
            let r = Rect::from_center_size(c, vec2(13.5, 10.5));
            p.rect_stroke(r, CornerRadius::same(3), s, egui::StrokeKind::Inside);
            p.add(egui::Shape::convex_polygon(
                vec![
                    pos2(c.x - 1.8, c.y - 2.6),
                    pos2(c.x + 3.0, c.y),
                    pos2(c.x - 1.8, c.y + 2.6),
                ],
                color,
                Stroke::NONE,
            ));
        }
        ChannelId::Aux => {
            p.circle_filled(pos2(c.x, c.y - 3.8), 1.9, color);
            p.circle_filled(pos2(c.x - 3.8, c.y + 3.2), 1.9, color);
            p.circle_filled(pos2(c.x + 3.8, c.y + 3.2), 1.9, color);
        }
        ChannelId::Mic => {
            let cap = Rect::from_center_size(pos2(c.x, c.y - 2.0), vec2(5.0, 7.6));
            p.rect_stroke(cap, CornerRadius::same(3), s, egui::StrokeKind::Inside);
            p.line_segment([pos2(c.x - 4.6, c.y - 0.4), pos2(c.x - 4.6, c.y + 1.4)], s);
            p.line_segment([pos2(c.x - 4.6, c.y + 1.4), pos2(c.x, c.y + 3.8)], s);
            p.line_segment([pos2(c.x, c.y + 3.8), pos2(c.x + 4.6, c.y + 1.4)], s);
            p.line_segment([pos2(c.x + 4.6, c.y + 1.4), pos2(c.x + 4.6, c.y - 0.4)], s);
            p.line_segment([pos2(c.x, c.y + 3.8), pos2(c.x, c.y + 6.0)], s);
            p.line_segment([pos2(c.x - 2.8, c.y + 6.0), pos2(c.x + 2.8, c.y + 6.0)], s);
        }
    }
}

/// Subtle circular icon button with crisp vector gear icon.
pub fn gear_circle_button(ui: &mut Ui, tooltip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if resp.hovered() {
            Color32::from_rgb(48, 51, 61)
        } else {
            Color32::from_rgb(33, 35, 42)
        };
        let c = rect.center();
        p.circle_filled(c, 12.0, bg);
        p.circle_stroke(c, 12.0, Stroke::new(1.0_f32, BORDER_HAIRLINE));
        let fg = if resp.hovered() {
            Color32::WHITE
        } else {
            TEXT_SECONDARY
        };
        p.circle_stroke(c, 3.0, Stroke::new(1.4_f32, fg));
        for i in 0..6 {
            let a = (i as f32) * std::f32::consts::PI / 3.0;
            let p1 = pos2(c.x + a.cos() * 4.0, c.y + a.sin() * 4.0);
            let p2 = pos2(c.x + a.cos() * 5.8, c.y + a.sin() * 5.8);
            p.line_segment([p1, p2], Stroke::new(1.5_f32, fg));
        }
    }
    resp.on_hover_text(tooltip)
}

/// Subtle circular icon button with a crisp vector bug/ticket icon for reporting issues.
pub fn bug_circle_button(ui: &mut Ui, tooltip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if resp.hovered() {
            Color32::from_rgb(48, 51, 61)
        } else {
            Color32::from_rgb(33, 35, 42)
        };
        let c = rect.center();
        p.circle_filled(c, 12.0, bg);
        p.circle_stroke(c, 12.0, Stroke::new(1.0_f32, BORDER_HAIRLINE));
        let fg = if resp.hovered() {
            ACCENT_AMBER
        } else {
            TEXT_SECONDARY
        };
        let s = Stroke::new(1.25_f32, fg);
        // Bug body & head
        let body = Rect::from_center_size(pos2(c.x, c.y + 1.2), vec2(6.4, 7.6));
        p.rect_stroke(body, CornerRadius::same(3), s, egui::StrokeKind::Inside);
        p.circle_filled(pos2(c.x, c.y - 3.6), 1.8, fg);
        // Antennae
        p.line_segment([pos2(c.x - 1.2, c.y - 4.8), pos2(c.x - 3.0, c.y - 6.4)], s);
        p.line_segment([pos2(c.x + 1.2, c.y - 4.8), pos2(c.x + 3.0, c.y - 6.4)], s);
        // Six legs
        for dy in [-1.2_f32, 1.2, 3.6] {
            p.line_segment([pos2(c.x - 3.2, c.y + dy), pos2(c.x - 5.6, c.y + dy)], s);
            p.line_segment([pos2(c.x + 3.2, c.y + dy), pos2(c.x + 5.6, c.y + dy)], s);
        }
    }
    resp.on_hover_text(tooltip)
}

/// Subtle circular icon button with crisp vector right-chevron (open DSP/EQ).
pub fn chevron_circle_button(ui: &mut Ui, tooltip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if resp.hovered() {
            Color32::from_rgb(48, 51, 61)
        } else {
            Color32::from_rgb(33, 35, 42)
        };
        let c = rect.center();
        p.circle_filled(c, 11.0, bg);
        p.circle_stroke(c, 11.0, Stroke::new(1.0_f32, BORDER_HAIRLINE));
        let fg = if resp.hovered() {
            Color32::WHITE
        } else {
            TEXT_SECONDARY
        };
        let s = Stroke::new(1.6_f32, fg);
        p.line_segment([pos2(c.x - 1.8, c.y - 3.6), pos2(c.x + 2.2, c.y)], s);
        p.line_segment([pos2(c.x + 2.2, c.y), pos2(c.x - 1.8, c.y + 3.6)], s);
    }
    resp.on_hover_text(tooltip)
}

/// Subtle circular button with crisp 3-dots or collapse caret.
pub fn dots_circle_button(ui: &mut Ui, expanded: bool, tooltip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if resp.hovered() {
            Color32::from_rgb(48, 51, 61)
        } else {
            Color32::from_rgb(33, 35, 42)
        };
        let c = rect.center();
        p.circle_filled(c, 11.0, bg);
        p.circle_stroke(c, 11.0, Stroke::new(1.0_f32, BORDER_HAIRLINE));
        let fg = if resp.hovered() {
            Color32::WHITE
        } else {
            TEXT_SECONDARY
        };
        if expanded {
            let s = Stroke::new(1.6_f32, fg);
            p.line_segment([pos2(c.x - 3.5, c.y + 1.5), pos2(c.x, c.y - 2.0)], s);
            p.line_segment([pos2(c.x, c.y - 2.0), pos2(c.x + 3.5, c.y + 1.5)], s);
        } else {
            for dx in [-3.8_f32, 0.0, 3.8] {
                p.circle_filled(pos2(c.x + dx, c.y), 1.3, fg);
            }
        }
    }
    resp.on_hover_text(tooltip)
}

/// Small crisp vector status dot (replaces missing Unicode bullet glyphs).
pub fn status_dot(ui: &mut Ui, color: Color32, filled: bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(9.0, 12.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if filled {
            p.circle_filled(rect.center(), 3.4, color);
        } else {
            p.circle_stroke(rect.center(), 3.2, Stroke::new(1.3_f32, color));
        }
    }
}

/// UTF-8 char-boundary-safe suffix truncation (`"prefix..."`), keeping at most `max_chars` characters.
pub fn truncate_end(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return s.chars().take(max_chars).collect();
    }
    let mut out: String = s.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

/// UTF-8 char-boundary-safe prefix truncation (`"...suffix"`), keeping the tail within `max_chars` characters.
pub fn truncate_start(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return s.chars().skip(count - max_chars).collect();
    }
    let keep = max_chars - 3;
    let tail: String = s.chars().skip(count - keep).collect();
    format!("...{tail}")
}

/// Draws a dimmed modal scrim over the background workspace to block pointer interaction behind open modals.
/// Returns `true` if the user clicked on the scrim outside the modal.
pub fn draw_modal_backdrop(ctx: &egui::Context, id_salt: &str) -> bool {
    let screen = ctx.screen_rect();
    let mut clicked = false;
    egui::Area::new(egui::Id::new(id_salt))
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .constrain(false)
        .interactable(true)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(135));
            clicked = resp.clicked();
        });
    clicked
}

/// Returns `true` when Escape was pressed and no combo/dropdown popup is currently open.
pub fn modal_escape_pressed(ctx: &egui::Context) -> bool {
    !ctx.memory(|m| m.any_popup_open()) && ctx.input(|i| i.key_pressed(egui::Key::Escape))
}

/// Parameters for `draggable_app_chip`.
pub struct AppChipProps<'a> {
    pub name: &'a str,
    pub accent: Color32,
    pub fill: Color32,
    pub stroke_col: Color32,
    pub width: f32,
    pub draggable: bool,
    pub being_dragged: bool,
    pub info_title: &'a str,
    pub info_desc: &'a str,
    pub process_name: &'a str,
    pub pid: u32,
    pub exe_path: &'a str,
}

/// Result of `draggable_app_chip`, separating clicks on the `?` info badge from routing clicks.
pub struct AppChipResponse {
    pub response: Response,
    pub info_hovered: bool,
}

/// Custom GPU-painted draggable app chip with `Sense::click_and_drag()`, colored dot,
/// built-in `?` info badge (shows real app name, publisher, process & path on hover), and 6-dot drag grip.
pub fn draggable_app_chip(ui: &mut Ui, props: &AppChipProps<'_>) -> AppChipResponse {
    let sense = if props.draggable {
        Sense::click_and_drag()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(props.width.max(72.0), 26.0), sense);

    let q_center = pos2(
        if props.draggable {
            rect.right() - 24.0
        } else {
            rect.right() - 12.0
        },
        rect.center().y,
    );
    // Use `resp.hover_pos()` (layer-aware) so modals drawn above the mixer never trigger `?` hover.
    let q_hovered = resp
        .hover_pos()
        .is_some_and(|pt| pt.distance(q_center) <= 9.0);

    if props.draggable && resp.hovered() && !q_hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if props.being_dragged {
            Color32::from_rgba_unmultiplied(
                props.accent.r(),
                props.accent.g(),
                props.accent.b(),
                14,
            )
        } else if resp.hovered() && props.draggable {
            Color32::from_rgba_unmultiplied(
                props.accent.r(),
                props.accent.g(),
                props.accent.b(),
                44,
            )
        } else {
            props.fill
        };
        let border = if resp.hovered() && props.draggable {
            props.accent
        } else {
            props.stroke_col
        };

        p.rect_filled(rect, CornerRadius::same(7), bg);
        p.rect_stroke(
            rect,
            CornerRadius::same(7),
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );

        // Crisp colored leading circle dot
        p.circle_filled(pos2(rect.left() + 11.0, rect.center().y), 3.3, props.accent);

        // App name (clipped cleanly before the `?` icon)
        let text_col = if props.being_dragged {
            TEXT_MUTED
        } else {
            TEXT_PRIMARY
        };
        let text_max_x = q_center.x - 10.0;
        let clip_rect = Rect::from_min_max(
            pos2(rect.left() + 19.0, rect.top()),
            pos2(text_max_x.max(rect.left() + 24.0), rect.bottom()),
        );
        p.with_clip_rect(clip_rect).text(
            pos2(rect.left() + 20.0, rect.center().y),
            Align2::LEFT_CENTER,
            props.name,
            FontId::proportional(11.2),
            text_col,
        );

        // Little circular `?` info icon inside the chip
        let q_bg = if q_hovered {
            Color32::from_rgba_unmultiplied(255, 255, 255, 42)
        } else {
            Color32::from_rgba_unmultiplied(255, 255, 255, 16)
        };
        let q_fg = if q_hovered {
            Color32::WHITE
        } else {
            TEXT_SECONDARY
        };
        p.circle_filled(q_center, 6.5, q_bg);
        p.circle_stroke(
            q_center,
            6.5,
            Stroke::new(0.9_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 45)),
        );
        p.text(
            q_center,
            Align2::CENTER_CENTER,
            "?",
            FontId::proportional(9.2),
            q_fg,
        );

        // Subtle 6-dot drag grip on right edge
        if props.draggable {
            let gx = rect.right() - 9.0;
            let gy = rect.center().y;
            let grip_col = if resp.hovered() {
                TEXT_SECONDARY
            } else {
                Color32::from_rgba_unmultiplied(154, 160, 172, 95)
            };
            for dx in [-1.8_f32, 1.8] {
                for dy in [-3.4_f32, 0.0, 3.4] {
                    p.circle_filled(pos2(gx + dx, gy + dy), 0.85, grip_col);
                }
            }
        }
    }

    // Rich Apple-style info tooltip when hovering `?` (or hovering the chip while not dragging)
    if !props.being_dragged && (q_hovered || resp.hovered()) {
        resp.clone().on_hover_ui(|ui| {
            ui.set_max_width(300.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.label(
                    egui::RichText::new(props.info_title)
                        .strong()
                        .size(12.5)
                        .color(TEXT_PRIMARY),
                );
                if !props.info_desc.is_empty() {
                    ui.label(
                        egui::RichText::new(props.info_desc)
                            .size(11.3)
                            .color(TEXT_SECONDARY),
                    );
                }
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(format!(
                        "Process: {}  (PID {})",
                        props.process_name, props.pid
                    ))
                    .monospace()
                    .size(10.2)
                    .color(TEXT_MUTED),
                );
                if !props.exe_path.is_empty() {
                    let short_path = truncate_start(props.exe_path, 54);
                    ui.label(
                        egui::RichText::new(short_path)
                            .monospace()
                            .size(9.8)
                            .color(TEXT_MUTED),
                    );
                }
                if props.draggable {
                    ui.add_space(2.0);
                    ui.label(
                        egui::RichText::new("Drag onto any channel strip or click to route")
                            .size(10.2)
                            .color(ACCENT_BLUE),
                    );
                }
            });
        });
    }

    AppChipResponse {
        response: resp,
        info_hovered: q_hovered,
    }
}

/// macOS-style rounded card container with subtle hairline border and generous padding.
pub fn apple_card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::same(16))
}

/// Subtle Apple-style circular `?` badge with a clean wrapped explanation tooltip on hover.
pub fn help_tip(ui: &mut Ui, explanation: &str) {
    let (rect, resp) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = resp.hovered();
        let bg = if hovered {
            Color32::from_rgb(56, 60, 72)
        } else {
            Color32::from_rgb(34, 36, 44)
        };
        let border = if hovered {
            BORDER_STRONG
        } else {
            BORDER_SUBTLE
        };
        let fg = if hovered { Color32::WHITE } else { TEXT_MUTED };
        p.circle_filled(rect.center(), 7.5, bg);
        p.circle_stroke(rect.center(), 7.5, Stroke::new(1.0_f32, border));
        p.text(
            rect.center(),
            Align2::CENTER_CENTER,
            "?",
            FontId::proportional(10.0),
            fg,
        );
    }

    resp.on_hover_ui(|ui| {
        ui.set_max_width(275.0);
        ui.label(
            egui::RichText::new(explanation)
                .size(11.8)
                .color(TEXT_PRIMARY),
        );
    });
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t).round() as u8 };
    Color32::from_rgba_unmultiplied(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()), 255)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_helpers_handle_multibyte_utf8_safely() {
        let french_path =
            r"C:\Users\Frédéric_Éléphant\AppData\Local\Programs\日本語アプリ\super_long_app.exe";
        let head = truncate_end(french_path, 32);
        assert!(head.ends_with("..."));
        assert!(head.chars().count() <= 32);

        let tail = truncate_start(french_path, 54);
        assert!(tail.starts_with("..."));
        assert!(tail.chars().count() <= 54);

        let emoji = "🎮🔥🎵_clip_name_with_many_émojis_and_accents_éèêë_1234567890";
        assert_eq!(truncate_end(emoji, 12).chars().count(), 12);
        assert_eq!(truncate_start(emoji, 12).chars().count(), 12);
        assert_eq!(truncate_end("abc", 10), "abc");
        assert_eq!(truncate_start("abc", 10), "abc");
        assert_eq!(truncate_end("éééé", 2), "éé");
        assert_eq!(truncate_start("éééé", 2), "éé");
        assert_eq!(truncate_end("éééé", 0), "");
        assert_eq!(truncate_start("éééé", 0), "");
    }
}
