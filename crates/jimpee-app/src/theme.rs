use audio_core::ChannelId;
use egui::{Color32, CornerRadius, Stroke, Style, Visuals};

// ============================================================================
// Sober Apple-Style Dark Palette (macOS Sequoia / Pro Audio inspired)
// ============================================================================

pub const BG_ROOT: Color32 = Color32::from_rgb(17, 18, 20); // #111214 deep neutral charcoal
pub const BG_TOPBAR: Color32 = Color32::from_rgb(21, 22, 26); // #15161a toolbar
pub const BG_PANEL: Color32 = Color32::from_rgb(25, 26, 30); // #191a1e strip/surface
pub const BG_CARD: Color32 = Color32::from_rgb(29, 31, 36); // #1d1f24 elevated card
pub const BG_HEADER: Color32 = Color32::from_rgb(22, 23, 27); // #16171b
pub const BG_WELL: Color32 = Color32::from_rgb(19, 20, 24); // #131418 recessed well
pub const BG_TRACK: Color32 = Color32::from_rgb(15, 16, 19); // #0f1013 fader/slider groove

pub const BORDER_HAIRLINE: Color32 = Color32::from_rgb(40, 42, 50); // subtle 1px hairline
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(46, 49, 58);
pub const BORDER_STRONG: Color32 = Color32::from_rgb(64, 68, 80);

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(242, 244, 247); // crisp off-white
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(154, 160, 172); // calm neutral gray
pub const TEXT_MUTED: Color32 = Color32::from_rgb(104, 110, 124); // subtle caption gray

pub const ACCENT_BLUE: Color32 = Color32::from_rgb(10, 132, 255); // Apple System Blue #0a84ff
pub const ACCENT_GREEN: Color32 = Color32::from_rgb(48, 209, 88); // Apple System Green #30d158
pub const ACCENT_CYAN: Color32 = Color32::from_rgb(100, 210, 255); // Apple Cyan #64d2ff
pub const ACCENT_PINK: Color32 = Color32::from_rgb(255, 55, 95); // Apple Pink #ff375f
pub const ACCENT_PURPLE: Color32 = Color32::from_rgb(191, 90, 242); // Apple Purple #bf5af2
pub const ACCENT_AMBER: Color32 = Color32::from_rgb(255, 159, 10); // Apple Orange #ff9f0a
pub const DANGER_RED: Color32 = Color32::from_rgb(255, 69, 58); // Apple System Red #ff453a

pub fn channel_color(ch: ChannelId) -> Color32 {
    match ch {
        ChannelId::Master => ACCENT_BLUE,
        ChannelId::Game => ACCENT_GREEN,
        ChannelId::Chat => ACCENT_CYAN,
        ChannelId::Media => ACCENT_PINK,
        ChannelId::Aux => ACCENT_PURPLE,
        ChannelId::Mic => ACCENT_AMBER,
    }
}

pub fn channel_title(ch: ChannelId) -> &'static str {
    match ch {
        ChannelId::Master => "Master",
        ChannelId::Game => "Game",
        ChannelId::Chat => "Chat",
        ChannelId::Media => "Media",
        ChannelId::Aux => "Aux",
        ChannelId::Mic => "Mic",
    }
}

/// Soft, sober tinted chip colors for routed apps (translucent fill + crisp border + readable light text).
pub fn channel_chip_style(ch: ChannelId) -> (Color32, Color32, Color32) {
    let c = channel_color(ch);
    let fill = Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 26);
    let stroke = Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 72);
    (fill, stroke, TEXT_PRIMARY)
}

pub fn apply_jimpee_theme(ctx: &egui::Context) {
    let mut style = Style::default();
    let mut v = Visuals::dark();

    v.panel_fill = BG_ROOT;
    v.window_fill = BG_CARD;
    v.window_stroke = Stroke::new(1.0_f32, BORDER_STRONG);
    v.window_corner_radius = CornerRadius::same(12);
    v.window_shadow = egui::epaint::Shadow {
        offset: [0, 12],
        blur: 32,
        spread: 0,
        color: Color32::from_black_alpha(150),
    };
    v.popup_shadow = egui::epaint::Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: Color32::from_black_alpha(120),
    };

    v.extreme_bg_color = BG_WELL;
    v.faint_bg_color = BG_HEADER;
    v.override_text_color = Some(TEXT_PRIMARY);

    v.widgets.noninteractive.bg_fill = BG_PANEL;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_HAIRLINE);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_SECONDARY);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    v.widgets.inactive.bg_fill = Color32::from_rgb(36, 38, 45);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.inactive.corner_radius = CornerRadius::same(7);

    v.widgets.hovered.bg_fill = Color32::from_rgb(46, 49, 58);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, BORDER_STRONG);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.hovered.corner_radius = CornerRadius::same(7);

    v.widgets.active.bg_fill = ACCENT_BLUE;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_BLUE);
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.active.corner_radius = CornerRadius::same(7);

    v.selection.bg_fill = Color32::from_rgba_unmultiplied(10, 132, 255, 65);
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT_BLUE);

    style.visuals = v;
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.combo_width = 140.0;
    // JIMPEE is dark-only: pin the theme so egui never switches to its untouched light style
    // when Windows is in light mode. Must come first, as `set_style` only edits the active theme.
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_style(style);
}

/// Procedurally generates a sleek minimal Apple-style RGBA icon (32x32) for window & System Tray.
pub fn generate_icon_rgba(size: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let center = (size as f32 - 1.0) * 0.5;
    let r_sq = size as f32 * 0.45;

    let set_px = |buf: &mut [u8], x: u32, y: u32, c: [u8; 4]| {
        if x < size && y < size {
            let i = ((y * size + x) * 4) as usize;
            buf[i..i + 4].copy_from_slice(&c);
        }
    };

    // Squircle-like rounded dark badge with subtle border
    for y in 0..size {
        for x in 0..size {
            let dx = (x as f32 - center).abs();
            let dy = (y as f32 - center).abs();
            let p4 = (dx.powi(4) + dy.powi(4)).powf(0.25);
            if p4 <= r_sq - 1.2 {
                set_px(&mut rgba, x, y, [24, 26, 31, 255]);
            } else if p4 <= r_sq {
                set_px(&mut rgba, x, y, [70, 76, 92, 255]);
            }
        }
    }

    // 3 minimalist crisp white/blue acoustic bars
    let bar_w = (size as f32 * 0.12).max(2.0) as u32;
    let gap = (size as f32 * 0.09).max(2.0) as u32;
    let total_w = 3 * bar_w + 2 * gap;
    let start_x = (size.saturating_sub(total_w)) / 2;
    let specs: [([u8; 4], f32); 3] = [
        ([235, 238, 245, 255], 0.32),
        ([10, 132, 255, 255], 0.54),
        ([235, 238, 245, 255], 0.40),
    ];

    for (idx, (color, h_ratio)) in specs.iter().enumerate() {
        let bx = start_x + idx as u32 * (bar_w + gap);
        let bh = (size as f32 * h_ratio) as u32;
        let by = (size.saturating_sub(bh)) / 2;
        for y in by..(by + bh) {
            for x in bx..(bx + bar_w) {
                set_px(&mut rgba, x, y, *color);
            }
        }
    }

    rgba
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jimpee_dark_style_stays_active_when_system_reports_light_theme() {
        let ctx = egui::Context::default();
        apply_jimpee_theme(&ctx);

        let raw = egui::RawInput {
            system_theme: Some(egui::Theme::Light),
            ..Default::default()
        };
        let mut frame_style = None;
        let _ = ctx.run(raw, |ctx| frame_style = Some(ctx.style()));
        let style = frame_style.expect("frame should have run");

        assert!(style.visuals.dark_mode);
        assert_eq!(style.visuals.panel_fill, BG_ROOT);
        assert_eq!(style.visuals.extreme_bg_color, BG_WELL);
        assert_eq!(style.spacing.button_padding, egui::vec2(10.0, 5.0));
    }
}
