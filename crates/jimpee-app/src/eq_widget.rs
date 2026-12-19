use crate::theme::*;
use crate::widgets::*;
use audio_core::EqPreset;
use audio_dsp::{
    FilterType, ParametricEq10, ParametricEqConfig, DEFAULT_BAND_FREQS, DEFAULT_SAMPLE_RATE,
};
use egui::{pos2, vec2, Align, Align2, Color32, CornerRadius, FontId, Layout, Pos2, Rect, RichText, Sense, Stroke, Ui};

#[derive(Default)]
pub struct EqUiState {
    pub selected_band: usize,
    pub dragging_band: Option<usize>,
    pub show_save_box: bool,
    pub new_preset_name: String,
}

pub enum EqEvent {
    Changed,
    ApplyPreset(String),
    SavePreset(String),
}

const MIN_FREQ: f32 = 20.0;
const MAX_FREQ: f32 = 20_000.0;
const DB_RANGE: f32 = 12.0;

fn freq_to_x(freq: f32, rect: Rect) -> f32 {
    let log_min = MIN_FREQ.log10();
    let log_max = MAX_FREQ.log10();
    let t = (freq.clamp(MIN_FREQ, MAX_FREQ).log10() - log_min) / (log_max - log_min);
    rect.left() + t * rect.width()
}

fn x_to_freq(x: f32, rect: Rect) -> f32 {
    let log_min = MIN_FREQ.log10();
    let log_max = MAX_FREQ.log10();
    let t = ((x - rect.left()) / rect.width()).clamp(0.0, 1.0);
    10.0_f32.powf(log_min + t * (log_max - log_min))
}

fn db_to_y(db: f32, rect: Rect) -> f32 {
    let t = (DB_RANGE - db.clamp(-DB_RANGE, DB_RANGE)) / (2.0 * DB_RANGE);
    rect.top() + t * rect.height()
}

fn y_to_db(y: f32, rect: Rect) -> f32 {
    let t = ((y - rect.top()) / rect.height()).clamp(0.0, 1.0);
    DB_RANGE - t * (2.0 * DB_RANGE)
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
                    for (i, b) in eq.bands.iter_mut().enumerate() {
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
                ui.add(
                    egui::TextEdit::singleline(&mut ui_state.new_preset_name)
                        .hint_text("Preset name...")
                        .desired_width(240.0),
                );
                if ui
                    .add(
                        egui::Button::new(RichText::new("Save Preset").color(Color32::WHITE))
                            .fill(ACCENT_BLUE),
                    )
                    .clicked()
                    && !ui_state.new_preset_name.trim().is_empty()
                {
                    event = Some(EqEvent::SavePreset(ui_state.new_preset_name.trim().to_string()));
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
                if let Some(pointer) = resp.interact_pointer_pos() {
                    let mut closest = None;
                    let mut best_dist = 20.0_f32;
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
                    b.gain_db = (y_to_db(pointer.y, rect).clamp(-12.0, 12.0) * 10.0).round() / 10.0;
                    event = Some(EqEvent::Changed);
                }
            }
            if resp.drag_stopped() {
                ui_state.dragging_band = None;
            }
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

            const SAMPLES: usize = 128;
            let freqs: Vec<f32> = (0..SAMPLES)
                .map(|i| {
                    let t = i as f32 / (SAMPLES - 1) as f32;
                    10.0_f32.powf(MIN_FREQ.log10() + t * (MAX_FREQ.log10() - MIN_FREQ.log10()))
                })
                .collect();
            let dbs = ParametricEq10::response_curve_db(eq, &freqs, DEFAULT_SAMPLE_RATE);

            let curve_pts: Vec<Pos2> = freqs
                .iter()
                .zip(dbs.iter())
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
            for pair in curve_pts.windows(2) {
                let quad = vec![
                    pair[0],
                    pair[1],
                    pos2(pair[1].x, zero_y),
                    pos2(pair[0].x, zero_y),
                ];
                p.add(egui::Shape::convex_polygon(quad, fill_col, Stroke::NONE));
            }

            p.add(egui::Shape::line(curve_pts, Stroke::new(2.2_f32, curve_col)));

            // Clean Circular Band Handles
            for (i, b) in eq.bands.iter().enumerate() {
                let c = pos2(freq_to_x(b.freq_hz, rect), db_to_y(b.gain_db, rect));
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
                            format!("{}", format_freq(b.freq_hz))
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

            ui.add_space(6.0);
            ui.label(
                RichText::new(format!("{} Hz", b.freq_hz.round() as i32))
                    .monospace()
                    .size(11.0)
                    .color(TEXT_SECONDARY),
            );
            if apple_slider(ui, &mut b.freq_hz, 20.0..=20_000.0, accent, eq.enabled, 110.0)
                .changed()
            {
                b.freq_hz = b.freq_hz.round();
                event = Some(EqEvent::Changed);
            }

            ui.add_space(6.0);
            ui.label(
                RichText::new(format!("{:+.1} dB", b.gain_db))
                    .monospace()
                    .size(11.0)
                    .color(TEXT_SECONDARY),
            );
            if apple_slider(ui, &mut b.gain_db, -12.0..=12.0, accent, eq.enabled, 110.0).changed() {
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
            if ui.checkbox(&mut b.enabled, "Enabled").changed() {
                event = Some(EqEvent::Changed);
            }
        });
    });

    event
}
