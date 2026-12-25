use crate::theme::*;
use crate::widgets::*;
use audio_core::EqPreset;
use audio_dsp::{
    FilterType, ParametricEq10, ParametricEqConfig, DEFAULT_BAND_FREQS, DEFAULT_SAMPLE_RATE,
};
use egui::{
    pos2, vec2, Align, Align2, Color32, CornerRadius, FontId, Layout, Pos2, Rect, RichText, Sense,
    Stroke, Ui,
};

#[derive(Default)]
pub struct EqUiState {
    pub selected_band: usize,
    pub dragging_band: Option<usize>,
    pub show_save_box: bool,
    pub new_preset_name: String,
    cached_eq: Option<ParametricEqConfig>,
    cached_freqs: Vec<f32>,
    cached_dbs: Vec<f32>,
}

pub enum EqEvent {
    Changed,
    ApplyPreset(String),
    SavePreset(String),
}

const MIN_FREQ: f32 = 20.0;
const MAX_FREQ: f32 = 20_000.0;
const DB_RANGE: f32 = 12.0;
const CURVE_SAMPLES: usize = 128;

/// Maps frequency `[20 Hz .. 20 kHz]` logarithmically onto `[0.0 .. 1.0]`.
pub fn freq_to_slider_t(freq: f32) -> f32 {
    if !freq.is_finite() {
        return 0.5;
    }
    let log_min = MIN_FREQ.log10();
    let log_max = MAX_FREQ.log10();
    ((freq.clamp(MIN_FREQ, MAX_FREQ).log10() - log_min) / (log_max - log_min)).clamp(0.0, 1.0)
}

/// Maps normalized slider `[0.0 .. 1.0]` logarithmically onto `[20 Hz .. 20 kHz]`.
pub fn slider_t_to_freq(t: f32) -> f32 {
    let safe_t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let log_min = MIN_FREQ.log10();
    let log_max = MAX_FREQ.log10();
    10.0_f32
        .powf(log_min + safe_t * (log_max - log_min))
        .clamp(MIN_FREQ, MAX_FREQ)
}

fn freq_to_x(freq: f32, rect: Rect) -> f32 {
    rect.left() + freq_to_slider_t(freq) * rect.width()
}

fn x_to_freq(x: f32, rect: Rect) -> f32 {
    let t = ((x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0);
    slider_t_to_freq(t)
}

fn db_to_y(db: f32, rect: Rect) -> f32 {
    let safe_db = if db.is_finite() {
        db.clamp(-DB_RANGE, DB_RANGE)
    } else {
        0.0
    };
    let t = (DB_RANGE - safe_db) / (2.0 * DB_RANGE);
    rect.top() + t * rect.height()
}

fn y_to_db(y: f32, rect: Rect) -> f32 {
    let t = ((y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0);
    DB_RANGE - t * (2.0 * DB_RANGE)
}

/// Splits an EQ response curve's baseline fill into strictly convex polygons (never self-intersecting bowties across `zero_y`).
pub fn build_curve_fill_polygons(curve_pts: &[Pos2], zero_y: f32) -> Vec<Vec<Pos2>> {
    let mut polys = Vec::new();
    for pair in curve_pts.windows(2) {
        let p0 = pair[0];
        let p1 = pair[1];
        let d0 = p0.y - zero_y;
        let d1 = p1.y - zero_y;
        if d0.abs() < 0.05 && d1.abs() < 0.05 {
            continue;
        }
        if (d0 < 0.0 && d1 > 0.0) || (d0 > 0.0 && d1 < 0.0) {
            let frac = d0.abs() / (d0.abs() + d1.abs()).max(1e-6);
            let x_cross = p0.x + (p1.x - p0.x) * frac;
            let p_cross = pos2(x_cross, zero_y);
            polys.push(vec![p0, p_cross, pos2(p0.x, zero_y)]);
            polys.push(vec![p_cross, p1, pos2(p1.x, zero_y)]);
        } else {
            polys.push(vec![p0, p1, pos2(p1.x, zero_y), pos2(p0.x, zero_y)]);
        }
    }
    polys
}

fn format_freq(f: f32) -> String {
    if f >= 1000.0 {
        let khz = f / 1000.0;
        if (khz - khz.round()).abs() < 0.05 {
            format!("{}k", khz.round() as i32)
        } else {
            format!("{khz:.1}k")
        }
    } else {
        format!("{}", f.round() as i32)
    }
}

pub fn render_parametric_eq(
    ui: &mut Ui,
    ui_state: &mut EqUiState,
    eq: &mut ParametricEqConfig,
    accent: Color32,
    presets: &[EqPreset],
    active_preset_name: &str,
    category: &str,
) -> Option<EqEvent> {
    let mut event = None;

    apple_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());

        // Clean macOS Card Header
        ui.horizontal_wrapped(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Parametric Equalizer")
                            .strong()
                            .size(14.0)
                            .color(TEXT_PRIMARY),
                    );
                    help_tip(
                        ui,
                        "Shape 10 frequency bands from deep bass (20 Hz) to crisp treble (20 kHz). Drag numbered nodes on the curve or fine-tune Filter Type, Frequency, Gain (dB), and Q width below.",
                    );
                    egui::Frame::new()
                        .fill(BG_WELL)
                        .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(8, 2))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(active_preset_name)
                                    .size(10.8)
                                    .color(TEXT_SECONDARY),
                            );
                        });
                });
                ui.label(
                    RichText::new("10-band real-time biquad EQ · Drag nodes to shape response")
                        .size(11.0)
                        .color(TEXT_MUTED),
                );
            });

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if apple_toggle(ui, &mut eq.enabled, true).changed() {
                    event = Some(EqEvent::Changed);
                }
                ui.add_space(6.0);
                if ui.button("Reset").clicked() {
                    let defaults = ParametricEqConfig::default();
                    for (i, b) in eq.bands.iter_mut().enumerate() {
                        b.filter_type = defaults.bands[i].filter_type;
                        b.freq_hz = DEFAULT_BAND_FREQS[i];
                        b.gain_db = 0.0;
                        b.q = 1.0;
                        b.enabled = true;
                    }
                    event = Some(EqEvent::Changed);
                }
                if ui.button("Save").clicked() {
                    ui_state.show_save_box = !ui_state.show_save_box;
                }
                egui::ComboBox::from_id_salt(("eq_preset_select", category))
                    .selected_text(RichText::new("Presets").size(11.5).color(TEXT_SECONDARY))
                    .width(136.0)
                    .show_ui(ui, |ui| {
                        for p in presets.iter().filter(|p| {
                            p.category == "all" || p.category == category || !p.built_in
                        }) {
                            let label = if p.built_in {
                                p.name.clone()
                            } else {
                                format!("{} (Custom)", p.name)
                            };
                            if ui.selectable_label(active_preset_name == p.name, label).clicked() {
                                event = Some(EqEvent::ApplyPreset(p.id.clone()));
                            }
                        }
                    });
            });
        });

        if ui_state.show_save_box {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let name_resp = ui.add(
                    egui::TextEdit::singleline(&mut ui_state.new_preset_name)
                        .hint_text("Preset name...")
                        .desired_width(240.0),
                );
                let enter_submit =
                    name_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (ui
                    .add(
                        egui::Button::new(RichText::new("Save Preset").color(Color32::WHITE))
                            .fill(ACCENT_BLUE),
                    )
                    .clicked()
                    || enter_submit)
                    && !ui_state.new_preset_name.trim().is_empty()
                {
                    event = Some(EqEvent::SavePreset(
                        ui_state.new_preset_name.trim().to_string(),
                    ));
                    ui_state.new_preset_name.clear();
                    ui_state.show_save_box = false;
                }
            });
        }

        ui.add_space(10.0);

        // Sleek Obsidian Frequency Graph
        let graph_w = ui.available_width().max(300.0);
        let graph_h = 200.0;
        let (rect, resp) = ui.allocate_exact_size(vec2(graph_w, graph_h), Sense::click_and_drag());

        if eq.enabled {
            if resp.drag_started() || resp.clicked() {
                // Use press_origin first so fast pointer movement past drag threshold never misses a node.
                let hit_pos = ui
                    .input(|i| i.pointer.press_origin())
                    .filter(|pt| rect.expand(12.0).contains(*pt))
                    .or_else(|| resp.interact_pointer_pos());
                if let Some(pointer) = hit_pos {
                    let mut closest = None;
                    let mut best_dist = 22.0_f32;
                    for (i, b) in eq.bands.iter().enumerate() {
                        let p = pos2(freq_to_x(b.freq_hz, rect), db_to_y(b.gain_db, rect));
                        let d = p.distance(pointer);
                        if d < best_dist {
                            best_dist = d;
                            closest = Some(i);
                        }
                    }
                    if let Some(i) = closest {
                        ui_state.selected_band = i;
                        if resp.drag_started() {
                            ui_state.dragging_band = Some(i);
                        }
                    }
                }
            }
            if resp.dragged() {
                if let (Some(idx), Some(pointer)) =
                    (ui_state.dragging_band, resp.interact_pointer_pos())
                {
                    let b = &mut eq.bands[idx];
                    b.freq_hz = x_to_freq(pointer.x, rect).clamp(20.0, 20_000.0).round();
                    if !matches!(b.filter_type, FilterType::HighPass | FilterType::LowPass) {
                        b.gain_db =
                            (y_to_db(pointer.y, rect).clamp(-12.0, 12.0) * 10.0).round() / 10.0;
                    }
                    event = Some(EqEvent::Changed);
                }
            }
            if resp.drag_stopped() {
                ui_state.dragging_band = None;
            }
            // Mouse scroll-wheel adjusts Q width on the hovered EQ node (FabFilter / Sonar style).
            if resp.hovered() {
                let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
                if scroll_y.abs() > 0.1 {
                    if let Some(pointer) = resp.hover_pos() {
                        let mut closest = None;
                        let mut best_dist = 22.0_f32;
                        for (i, b) in eq.bands.iter().enumerate() {
                            let p = pos2(freq_to_x(b.freq_hz, rect), db_to_y(b.gain_db, rect));
                            let d = p.distance(pointer);
                            if d < best_dist {
                                best_dist = d;
                                closest = Some(i);
                            }
                        }
                        if let Some(i) = closest {
                            ui_state.selected_band = i;
                            let factor = if scroll_y > 0.0 { 1.08 } else { 1.0 / 1.08 };
                            eq.bands[i].q = (eq.bands[i].q * factor).clamp(0.2, 10.0);
                            event = Some(EqEvent::Changed);
                        }
                    }
                }
            }
        } else {
            ui_state.dragging_band = None;
        }

        if ui.is_rect_visible(rect) {
            let p = ui.painter_at(rect);
            p.rect_filled(rect, CornerRadius::same(10), Color32::from_rgb(18, 19, 23));
            p.rect_stroke(
                rect,
                CornerRadius::same(10),
                Stroke::new(1.0_f32, BORDER_HAIRLINE),
                egui::StrokeKind::Inside,
            );

            // Delicate horizontal dB grid
            for db in [12.0_f32, 6.0, 0.0, -6.0, -12.0] {
                let y = db_to_y(db, rect);
                let col = if db == 0.0 {
                    Color32::from_rgb(52, 56, 68)
                } else {
                    Color32::from_rgb(30, 32, 40)
                };
                p.line_segment(
                    [pos2(rect.left(), y), pos2(rect.right(), y)],
                    Stroke::new(1.0_f32, col),
                );
                if db != 12.0 && db != -12.0 {
                    let txt = if db > 0.0 {
                        format!("+{}", db as i32)
                    } else {
                        format!("{}", db as i32)
                    };
                    p.text(
                        pos2(rect.left() + 8.0, y - 3.0),
                        Align2::LEFT_BOTTOM,
                        txt,
                        FontId::monospace(9.5),
                        TEXT_MUTED,
                    );
                }
            }

            // Delicate vertical frequency grid
            for &f in &DEFAULT_BAND_FREQS {
                let x = freq_to_x(f, rect);
                p.line_segment(
                    [pos2(x, rect.top()), pos2(x, rect.bottom())],
                    Stroke::new(1.0_f32, Color32::from_rgb(28, 30, 37)),
                );
                p.text(
                    pos2(x, rect.bottom() - 5.0),
                    Align2::CENTER_BOTTOM,
                    format_freq(f),
                    FontId::monospace(9.5),
                    TEXT_MUTED,
                );
            }

            if ui_state.cached_freqs.len() != CURVE_SAMPLES {
                ui_state.cached_freqs = (0..CURVE_SAMPLES)
                    .map(|i| slider_t_to_freq(i as f32 / (CURVE_SAMPLES - 1) as f32))
                    .collect();
                ui_state.cached_eq = None;
            }
            if ui_state.cached_eq.as_ref() != Some(eq) {
                ui_state.cached_dbs =
                    ParametricEq10::response_curve_db(eq, &ui_state.cached_freqs, DEFAULT_SAMPLE_RATE);
                ui_state.cached_eq = Some(eq.clone());
            }

            let curve_pts: Vec<Pos2> = ui_state
                .cached_freqs
                .iter()
                .zip(ui_state.cached_dbs.iter())
                .map(|(&f, &db)| pos2(freq_to_x(f, rect), db_to_y(db, rect)))
                .collect();

            let curve_col = if eq.enabled {
                accent
            } else {
                Color32::from_rgb(84, 88, 100)
            };

            let zero_y = db_to_y(0.0, rect);
            let fill_col = Color32::from_rgba_unmultiplied(
                curve_col.r(),
                curve_col.g(),
                curve_col.b(),
                if eq.enabled { 34 } else { 12 },
            );
            for poly in build_curve_fill_polygons(&curve_pts, zero_y) {
                p.add(egui::Shape::convex_polygon(poly, fill_col, Stroke::NONE));
            }

            p.add(egui::Shape::line(curve_pts, Stroke::new(2.2_f32, curve_col)));

            // Clean Circular Band Handles
            for (i, b) in eq.bands.iter().enumerate() {
                let handle_db = if matches!(b.filter_type, FilterType::HighPass | FilterType::LowPass) {
                    0.0
                } else {
                    b.gain_db
                };
                let c = pos2(freq_to_x(b.freq_hz, rect), db_to_y(handle_db, rect));
                let sel = ui_state.selected_band == i;
                let r = if sel { 9.5 } else { 7.2 };
                if sel {
                    p.circle_filled(
                        c,
                        r + 4.0,
                        Color32::from_rgba_unmultiplied(curve_col.r(), curve_col.g(), curve_col.b(), 36),
                    );
                }
                p.circle_filled(
                    c,
                    r,
                    if sel {
                        Color32::WHITE
                    } else if b.enabled {
                        BG_CARD
                    } else {
                        Color32::from_rgb(42, 45, 54)
                    },
                );
                p.circle_stroke(
                    c,
                    r,
                    Stroke::new(if sel { 2.0_f32 } else { 1.6_f32 }, curve_col),
                );
                p.text(
                    c,
                    Align2::CENTER_CENTER,
                    format!("{}", i + 1),
                    FontId::proportional(9.2),
                    if sel { BG_ROOT } else { TEXT_PRIMARY },
                );
            }

            // Live readout HUD while dragging a node
            if let Some(drag_i) = ui_state.dragging_band {
                let b = &eq.bands[drag_i];
                let hud_txt = format!(
                    "Band {} · {} Hz · {:+.1} dB · Q {:.2}",
                    drag_i + 1,
                    b.freq_hz.round() as i32,
                    b.gain_db,
                    b.q
                );
                let hud_r = Rect::from_min_size(pos2(rect.right() - 210.0, rect.top() + 8.0), vec2(202.0, 20.0));
                p.rect_filled(hud_r, CornerRadius::same(6), Color32::from_rgba_unmultiplied(12, 14, 18, 220));
                p.rect_stroke(hud_r, CornerRadius::same(6), Stroke::new(1.0_f32, BORDER_SUBTLE), egui::StrokeKind::Inside);
                p.text(hud_r.center(), Align2::CENTER_CENTER, hud_txt, FontId::monospace(9.8), TEXT_PRIMARY);
            }
        }

        ui.add_space(8.0);

        // Apple Segmented Band Selector Strip
        egui::Frame::new()
            .fill(BG_WELL)
            .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(egui::Margin::same(3))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let chip_w = ((ui.available_width() - 9.0 * 3.0) / 10.0).max(30.0);
                    ui.spacing_mut().item_spacing.x = 3.0;
                    for (i, b) in eq.bands.iter().enumerate() {
                        let active = ui_state.selected_band == i;
                        let lbl = if chip_w >= 54.0 {
                            format_freq(b.freq_hz)
                        } else {
                            format!("{}", i + 1)
                        };
                        let btn = egui::Button::new(
                            RichText::new(lbl)
                                .size(10.5)
                                .color(if active { Color32::WHITE } else { TEXT_MUTED }),
                        )
                        .min_size(vec2(chip_w, 22.0))
                        .fill(if active {
                            Color32::from_rgb(48, 51, 61)
                        } else {
                            Color32::TRANSPARENT
                        })
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(6));

                        if ui.add(btn).clicked() {
                            ui_state.selected_band = i;
                        }
                    }
                });
            });

        ui.add_space(6.0);

        // Selected Band Fine Controls
        let idx = ui_state.selected_band.min(9);
        let b = &mut eq.bands[idx];
        ui.horizontal_wrapped(|ui| {
            let filter_name = |ft: FilterType| match ft {
                FilterType::Peak => "Peak",
                FilterType::LowShelf => "Low Shelf",
                FilterType::HighShelf => "High Shelf",
                FilterType::HighPass => "High Pass",
                FilterType::LowPass => "Low Pass",
            };
            ui.add_enabled_ui(eq.enabled, |ui| {
                egui::ComboBox::from_id_salt(("band_filter", category, idx))
                    .selected_text(filter_name(b.filter_type))
                    .width(92.0)
                    .show_ui(ui, |ui| {
                        for ft in [
                            FilterType::Peak,
                            FilterType::LowShelf,
                            FilterType::HighShelf,
                            FilterType::HighPass,
                            FilterType::LowPass,
                        ] {
                            if ui
                                .selectable_label(b.filter_type == ft, filter_name(ft))
                                .clicked()
                            {
                                b.filter_type = ft;
                                event = Some(EqEvent::Changed);
                            }
                        }
                    });
            });

            ui.add_space(6.0);
            ui.label(
                RichText::new(format!("{} Hz", b.freq_hz.round() as i32))
                    .monospace()
                    .size(11.0)
                    .color(TEXT_SECONDARY),
            );
            // Logarithmic frequency slider (20 Hz .. 20 kHz) for smooth low/mid/high precision.
            let mut log_t = freq_to_slider_t(b.freq_hz);
            if apple_slider(ui, &mut log_t, 0.0..=1.0, accent, eq.enabled, 110.0).changed() {
                b.freq_hz = slider_t_to_freq(log_t).round();
                event = Some(EqEvent::Changed);
            }

            ui.add_space(6.0);
            let gain_applicable = !matches!(b.filter_type, FilterType::HighPass | FilterType::LowPass);
            ui.label(
                RichText::new(format!("{:+.1} dB", b.gain_db))
                    .monospace()
                    .size(11.0)
                    .color(if gain_applicable { TEXT_SECONDARY } else { TEXT_MUTED }),
            );
            if apple_slider(
                ui,
                &mut b.gain_db,
                -12.0..=12.0,
                accent,
                eq.enabled && gain_applicable,
                110.0,
            )
            .changed()
            {
                b.gain_db = (b.gain_db * 10.0).round() / 10.0;
                event = Some(EqEvent::Changed);
            }

            ui.add_space(6.0);
            ui.label(
                RichText::new(format!("Q {:.2}", b.q))
                    .monospace()
                    .size(11.0)
                    .color(TEXT_SECONDARY),
            );
            if apple_slider(ui, &mut b.q, 0.2..=10.0, accent, eq.enabled, 84.0).changed() {
                event = Some(EqEvent::Changed);
            }

            ui.add_space(6.0);
            if ui
                .add_enabled(eq.enabled, egui::Checkbox::new(&mut b.enabled, "Enabled"))
                .changed()
            {
                event = Some(EqEvent::Changed);
            }
        });
    });

    event
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logarithmic_eq_frequency_mapping_roundtrips_and_centers_midband() {
        assert!((freq_to_slider_t(20.0) - 0.0).abs() < 1e-5);
        assert!((freq_to_slider_t(20_000.0) - 1.0).abs() < 1e-5);
        // Geometric mean of 20 Hz and 20,000 Hz is ~632.45 Hz -> exact slider midpoint 0.5
        let mid_freq = slider_t_to_freq(0.5);
        assert!((mid_freq - 632.4555).abs() < 0.5, "got {mid_freq}");
        for &f in &DEFAULT_BAND_FREQS {
            let rt = slider_t_to_freq(freq_to_slider_t(f));
            assert!((rt - f).abs() < 0.1, "freq {f} roundtripped to {rt}");
        }
        assert!(slider_t_to_freq(f32::NAN).is_finite());
        assert!(freq_to_slider_t(f32::NAN).is_finite());
    }

    #[test]
    fn zero_crossing_curve_splits_into_non_intersecting_triangles() {
        let zero_y = 100.0;
        let pts = vec![pos2(0.0, 80.0), pos2(20.0, 120.0), pos2(40.0, 130.0)];
        let polys = build_curve_fill_polygons(&pts, zero_y);
        // First segment crosses zero_y at x=10 -> 2 triangles; second stays below -> 1 quad
        assert_eq!(polys.len(), 3);
        assert_eq!(polys[0].len(), 3);
        assert_eq!(polys[1].len(), 3);
        assert_eq!(polys[2].len(), 4);
        assert!((polys[0][1].x - 10.0).abs() < 1e-4);
        assert!((polys[0][1].y - zero_y).abs() < 1e-4);
        // Verify no polygon straddles zero_y strictly on both sides
        for poly in &polys {
            let has_above = poly.iter().any(|pt| pt.y < zero_y - 1e-3);
            let has_below = poly.iter().any(|pt| pt.y > zero_y + 1e-3);
            assert!(
                !(has_above && has_below),
                "polygon straddles zero_y: {poly:?}"
            );
        }
    }
}
