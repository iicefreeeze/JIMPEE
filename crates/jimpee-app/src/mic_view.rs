use crate::eq_widget::{render_parametric_eq, EqEvent, EqUiState};
use crate::theme::*;
use crate::widgets::*;
use audio_core::{ChannelId, EqPreset, MeterSnapshot, MicApoStatus};
use audio_dsp::{AiNoiseModel, MicDspConfig};
use egui::{pos2, vec2, Align, Color32, CornerRadius, Layout, Pos2, RichText, Sense, Stroke, Ui};

pub struct MicUiState {
    pub show_gate_advanced: bool,
    pub show_eq: bool,
    pub eq_state: EqUiState,
}

impl Default for MicUiState {
    fn default() -> Self {
        Self {
            show_gate_advanced: false,
            show_eq: true,
            eq_state: EqUiState::default(),
        }
    }
}

pub enum MicViewEvent {
    DspChanged,
    EqChanged,
    ApplyPreset(String),
    SavePreset(String),
    InstallMicApo,
    UninstallMicApo,
}

#[allow(clippy::too_many_arguments)]
pub fn render_mic_view(
    ui: &mut Ui,
    ui_state: &mut MicUiState,
    dsp: &mut MicDspConfig,
    meters: &MeterSnapshot,
    apo_status: &MicApoStatus,
    apo_feedback: &str,
    presets: &[EqPreset],
    active_preset_name: &str,
) -> Option<MicViewEvent> {
    let mut event: Option<MicViewEvent> = None;
    let accent = channel_color(ChannelId::Mic);

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let max_w = ui.available_width().min(1060.0);
            let side_pad = ((ui.available_width() - max_w) * 0.5).max(0.0);

            ui.horizontal(|ui| {
                if side_pad > 0.0 {
                    ui.add_space(side_pad);
                }
                ui.vertical(|ui| {
                    ui.set_width(max_w);
                    let two_col = max_w >= 740.0;

                    // 0. Zero-Cable Direct Mic APO Banner
                    apple_card_frame().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            let dot_col = if apo_status.active_live {
                                ACCENT_GREEN
                            } else if apo_status.installed {
                                ACCENT_CYAN
                            } else {
                                ACCENT_AMBER
                            };
                            status_dot(ui, dot_col, true);
                            ui.label(
                                RichText::new(if apo_status.active_live {
                                    "Direct Mic APO Active"
                                } else if apo_status.installed {
                                    "Direct Mic APO Installed"
                                } else {
                                    "Direct Mic APO (No Virtual Cable)"
                                })
                                .strong()
                                .size(12.5)
                                .color(TEXT_PRIMARY),
                            );
                            help_tip(
                                ui,
                                "Installs jimpee_apo.dll directly onto your physical microphone inside Windows Audio Engine so Discord, OBS, and games automatically receive your AI Noise Cancellation, Noise Gate, and EQ with ZERO virtual cables.",
                            );

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if apo_status.installed {
                                    if ui.button("Uninstall APO").clicked() {
                                        event = Some(MicViewEvent::UninstallMicApo);
                                    }
                                    if ui.button("Re-attach to Current Mic").clicked() {
                                        event = Some(MicViewEvent::InstallMicApo);
                                    }
                                } else if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("Enable Direct Mic APO")
                                                .color(Color32::WHITE),
                                        )
                                        .fill(ACCENT_BLUE),
                                    )
                                    .clicked()
                                {
                                    event = Some(MicViewEvent::InstallMicApo);
                                }
                            });
                        });

                        if !apo_feedback.is_empty() {
                            ui.add_space(4.0);
                            ui.label(RichText::new(apo_feedback).size(11.0).color(ACCENT_CYAN));
                        }
                    });

                    ui.add_space(10.0);

                    // 1. Clean Top Monitoring & Status Pill Card
                    apple_card_frame().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            if apple_toggle(ui, &mut dsp.sidetone_enabled, true).changed() {
                                event = Some(MicViewEvent::DspChanged);
                            }
                            ui.label(RichText::new("Sidetone").strong().size(12.5));
                            help_tip(
                                ui,
                                "Hear your own microphone in your headphones with ultra-low latency so you can speak naturally without shouting.",
                            );
                            if apple_slider(
                                ui,
                                &mut dsp.sidetone_volume,
                                0.0..=1.0,
                                accent,
                                dsp.sidetone_enabled,
                                110.0,
                            )
                            .changed()
                            {
                                event = Some(MicViewEvent::DspChanged);
                            }
                            value_pill(
                                ui,
                                &format!("{}%", (dsp.sidetone_volume * 100.0).round() as i32),
                                46.0,
                            );

                            ui.add_space(10.0);
                            if ui.checkbox(&mut dsp.high_pass_enabled, "80 Hz High-Pass").changed() {
                                event = Some(MicViewEvent::DspChanged);
                            }
                            help_tip(
                                ui,
                                "Cuts deep sub-bass rumble below 80 Hz (PC fans, AC hum, desk vibrations, and mic bumps) without affecting your voice.",
                            );

                            ui.add_space(10.0);
                            let open = meters.mic_telemetry.gate_open;
                            status_dot(ui, if open { ACCENT_GREEN } else { TEXT_MUTED }, open);
                            ui.label(
                                RichText::new(if open { "Gate Open" } else { "Gate Closed" })
                                    .size(11.5)
                                    .color(if open { ACCENT_GREEN } else { TEXT_MUTED }),
                            );

                            if dsp.ai_noise_cancel.enabled {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(format!(
                                        "Voice {}%",
                                        (meters.mic_telemetry.vad_probability * 100.0).round()
                                            as i32
                                    ))
                                    .size(11.5)
                                    .color(ACCENT_CYAN),
                                );
                            }

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let eq_lbl = if ui_state.show_eq {
                                    "Hide Equalizer"
                                } else {
                                    "Show Equalizer"
                                };
                                if ui.button(eq_lbl).clicked() {
                                    ui_state.show_eq = !ui_state.show_eq;
                                }
                            });
                        });
                    });

                    ui.add_space(12.0);

                    // 2. AI Noise Cancellation Hero Card (Sober Apple Pro Style)
                    apple_card_frame().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("AI Noise Cancellation")
                                            .strong()
                                            .size(14.5)
                                            .color(TEXT_PRIMARY),
                                    );
                                    help_tip(
                                        ui,
                                        "Uses a local neural network (RNNoise) to isolate your voice and strip out fans, mechanical keyboards, mouse clicks, and room noise in real time. Slide toward Max for stronger suppression.",
                                    );
                                });
                                ui.label(
                                    RichText::new(
                                        "Dual-Pass ClearCast AI + Click Killer · Crushes mouse clicks, keyboards, fans & distant phone bleed",
                                    )
                                    .size(11.2)
                                    .color(TEXT_MUTED),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if apple_toggle(ui, &mut dsp.ai_noise_cancel.enabled, true)
                                    .changed()
                                {
                                    event = Some(MicViewEvent::DspChanged);
                                }
                                ui.add_space(10.0);
                                // Engine selector: RNNoise (Fast) vs DeepFilterNet3 (Strong)
                                egui::Frame::new()
                                    .fill(BG_WELL)
                                    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(egui::Margin::same(2))
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing.x = 2.0;
                                        for (model, label, tip) in [
                                            (
                                                AiNoiseModel::DeepFilterNet3,
                                                "DeepFilterNet3 (Strong)",
                                                "Stronger suppression for heavy mechanical keyboards, loud mouse clicks & room/phone speaker bleed (slightly higher CPU).",
                                            ),
                                            (
                                                AiNoiseModel::RnNoise,
                                                "RNNoise (Fast)",
                                                "Ultra-lightweight pure-Rust neural denoiser (<1% CPU, 10 ms frame). Best for everyday low-latency gaming.",
                                            ),
                                        ] {
                                            let active = dsp.ai_noise_cancel.model == model;
                                            let btn = egui::Button::new(
                                                RichText::new(label).size(10.8).color(if active {
                                                    Color32::WHITE
                                                } else {
                                                    TEXT_SECONDARY
                                                }),
                                            )
                                            .fill(if active {
                                                ACCENT_BLUE
                                            } else {
                                                Color32::TRANSPARENT
                                            })
                                            .stroke(Stroke::NONE)
                                            .corner_radius(CornerRadius::same(5));
                                            if ui.add(btn).on_hover_text(tip).clicked() && !active {
                                                dsp.ai_noise_cancel.model = model;
                                                event = Some(MicViewEvent::DspChanged);
                                            }
                                        }
                                    });
                            });
                        });

                        ui.add_space(10.0);

                        egui::Frame::new()
                            .fill(BG_WELL)
                            .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(egui::Margin::symmetric(14, 10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    let wave_w = (ui.available_width() * 0.24).clamp(110.0, 180.0);
                                    let (wave_rect, _) =
                                        ui.allocate_exact_size(vec2(wave_w, 38.0), Sense::hover());
                                    if ui.is_rect_visible(wave_rect) {
                                        let p = ui.painter();
                                        let samples = &meters.mic_waveform;
                                        let n = samples.len().max(2);
                                        let mid_y = wave_rect.center().y;
                                        let enabled = dsp.ai_noise_cancel.enabled;
                                        let strength = dsp.ai_noise_cancel.strength;

                                        let pts: Vec<Pos2> = (0..n)
                                            .map(|i| {
                                                let t = i as f32 / (n - 1) as f32;
                                                let x = wave_rect.left() + t * wave_rect.width();
                                                let env =
                                                    (t * std::f32::consts::PI).sin().powf(1.5);
                                                let raw = samples.get(i).copied().unwrap_or(0.0);
                                                let live = if raw.is_finite() && raw.abs() > 0.012 {
                                                    raw
                                                } else {
                                                    0.0
                                                };
                                                let amp = if enabled {
                                                    live * env * (0.45 + strength * 0.95)
                                                } else {
                                                    live * env * 0.25
                                                };
                                                let y = mid_y
                                                    - amp.clamp(-1.0, 1.0)
                                                        * (wave_rect.height() * 0.44);
                                                pos2(x, y)
                                            })
                                            .collect();

                                        p.add(egui::Shape::line(
                                            pts,
                                            Stroke::new(
                                                2.0_f32,
                                                if enabled {
                                                    ACCENT_CYAN
                                                } else {
                                                    Color32::from_rgb(72, 76, 88)
                                                },
                                            ),
                                        ));
                                    }

                                    ui.add_space(12.0);
                                    ui.label(RichText::new("Min").size(11.0).color(TEXT_MUTED));
                                    let sl_w = (ui.available_width() - 44.0).max(80.0);
                                    if apple_slider(
                                        ui,
                                        &mut dsp.ai_noise_cancel.strength,
                                        0.0..=1.0,
                                        ACCENT_BLUE,
                                        dsp.ai_noise_cancel.enabled,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        event = Some(MicViewEvent::DspChanged);
                                    }
                                    ui.label(RichText::new("Max").size(11.0).color(TEXT_MUTED));
                                });
                            });
                    });

                    ui.add_space(12.0);

                    // 3. Noise Reduction & Noise Gate
                    let nr_locked = dsp.ai_noise_cancel.enabled;

                    let mut draw_nr = |ui: &mut Ui| -> bool {
                        let mut changed = false;
                        apple_card_frame().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Noise Reduction")
                                            .strong()
                                            .size(13.5)
                                            .color(if nr_locked { TEXT_MUTED } else { TEXT_PRIMARY }),
                                    );
                                    help_tip(
                                        ui,
                                        "Lightweight non-AI fallback used when AI Noise Cancellation is off. Background lowers constant hum/fans; Impact softens sharp clicks and desk taps.",
                                    );
                                    if nr_locked {
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new("Managed by AI")
                                                        .size(10.5)
                                                        .color(TEXT_MUTED),
                                                );
                                            },
                                        );
                                    }
                                });
                                ui.label(
                                    RichText::new(if nr_locked {
                                        "Paused while AI Noise Cancellation is active"
                                    } else {
                                        "Lightweight non-AI background & transient suppression"
                                    })
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                                );
                                ui.add_space(8.0);

                                let sl_w = (ui.available_width() - 190.0).max(60.0);
                                ui.horizontal(|ui| {
                                    if apple_toggle(
                                        ui,
                                        &mut dsp.noise_reduction.background_enabled,
                                        !nr_locked,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    ui.add_sized(
                                        vec2(72.0, 18.0),
                                        egui::Label::new(
                                            RichText::new("Background").size(11.5).color(
                                                if nr_locked { TEXT_MUTED } else { TEXT_SECONDARY },
                                            ),
                                        ),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut dsp.noise_reduction.background_amount,
                                        0.0..=1.0,
                                        ACCENT_BLUE,
                                        !nr_locked && dsp.noise_reduction.background_enabled,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    value_pill(
                                        ui,
                                        &format!("{:.2}", dsp.noise_reduction.background_amount),
                                        48.0,
                                    );
                                });

                                ui.horizontal(|ui| {
                                    if apple_toggle(
                                        ui,
                                        &mut dsp.noise_reduction.impact_enabled,
                                        !nr_locked,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    ui.add_sized(
                                        vec2(72.0, 18.0),
                                        egui::Label::new(
                                            RichText::new("Impact").size(11.5).color(if nr_locked {
                                                TEXT_MUTED
                                            } else {
                                                TEXT_SECONDARY
                                            }),
                                        ),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut dsp.noise_reduction.impact_amount,
                                        0.0..=1.0,
                                        ACCENT_BLUE,
                                        !nr_locked && dsp.noise_reduction.impact_enabled,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    value_pill(
                                        ui,
                                        &format!("{:.2}", dsp.noise_reduction.impact_amount),
                                        48.0,
                                    );
                                });
                            });
                        });
                        changed
                    };

                    let mut draw_gate = |ui: &mut Ui| -> bool {
                        let mut changed = false;
                        apple_card_frame().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Noise Gate")
                                            .strong()
                                            .size(13.5)
                                            .color(TEXT_PRIMARY),
                                    );
                                    help_tip(
                                        ui,
                                        "Automatically mutes your mic whenever you stop speaking so background noise stays completely silent. Lower the threshold (e.g. -55 dB) if quiet words get cut off, or let Auto-compute track room noise.",
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if apple_toggle(ui, &mut dsp.noise_gate.enabled, true)
                                            .changed()
                                        {
                                            changed = true;
                                        }
                                        if dots_circle_button(
                                            ui,
                                            ui_state.show_gate_advanced,
                                            "Attack / Hold / Release",
                                        )
                                        .clicked()
                                        {
                                            ui_state.show_gate_advanced =
                                                !ui_state.show_gate_advanced;
                                        }
                                    });
                                });
                                ui.label(
                                    RichText::new("Silences mic audio below the noise floor")
                                        .size(11.0)
                                        .color(TEXT_MUTED),
                                );
                                ui.add_space(8.0);

                                let display_db = if dsp.noise_gate.auto_threshold {
                                    meters.mic_telemetry.effective_gate_threshold_db
                                } else {
                                    dsp.noise_gate.threshold_db
                                };
                                let mut thresh = display_db;
                                let sl_w = (ui.available_width() - 154.0).max(65.0);
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        vec2(66.0, 18.0),
                                        egui::Label::new(
                                            RichText::new("Threshold")
                                                .size(11.5)
                                                .color(TEXT_SECONDARY),
                                        ),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut thresh,
                                        -80.0..=0.0,
                                        ACCENT_BLUE,
                                        dsp.noise_gate.enabled && !dsp.noise_gate.auto_threshold,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        dsp.noise_gate.threshold_db =
                                            (thresh * 10.0).round() / 10.0;
                                        changed = true;
                                    }
                                    value_pill(ui, &format!("{:.1} dB", display_db), 64.0);
                                });

                                ui.add_space(4.0);
                                if ui
                                    .add_enabled(
                                        dsp.noise_gate.enabled,
                                        egui::Checkbox::new(
                                            &mut dsp.noise_gate.auto_threshold,
                                            "Auto-compute threshold from room noise",
                                        ),
                                    )
                                    .changed()
                                {
                                    changed = true;
                                }

                                if ui_state.show_gate_advanced {
                                    ui.add_space(4.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "Atk {}ms",
                                                dsp.noise_gate.attack_ms as i32
                                            ))
                                            .size(10.5)
                                            .color(TEXT_MUTED),
                                        );
                                        if apple_slider(
                                            ui,
                                            &mut dsp.noise_gate.attack_ms,
                                            1.0..=50.0,
                                            ACCENT_BLUE,
                                            dsp.noise_gate.enabled,
                                            62.0,
                                        )
                                        .changed()
                                        {
                                            changed = true;
                                        }
                                        ui.label(
                                            RichText::new(format!(
                                                "Hold {}ms",
                                                dsp.noise_gate.hold_ms as i32
                                            ))
                                            .size(10.5)
                                            .color(TEXT_MUTED),
                                        );
                                        if apple_slider(
                                            ui,
                                            &mut dsp.noise_gate.hold_ms,
                                            10.0..=300.0,
                                            ACCENT_BLUE,
                                            dsp.noise_gate.enabled,
                                            62.0,
                                        )
                                        .changed()
                                        {
                                            changed = true;
                                        }
                                        ui.label(
                                            RichText::new(format!(
                                                "Rel {}ms",
                                                dsp.noise_gate.release_ms as i32
                                            ))
                                            .size(10.5)
                                            .color(TEXT_MUTED),
                                        );
                                        if apple_slider(
                                            ui,
                                            &mut dsp.noise_gate.release_ms,
                                            20.0..=500.0,
                                            ACCENT_BLUE,
                                            dsp.noise_gate.enabled,
                                            62.0,
                                        )
                                        .changed()
                                        {
                                            changed = true;
                                        }
                                    });
                                }
                            });
                        });
                        changed
                    };

                    let mut r1 = false;
                    if two_col {
                        ui.columns(2, |cols| {
                            r1 |= draw_nr(&mut cols[0]);
                            r1 |= draw_gate(&mut cols[1]);
                        });
                    } else {
                        r1 |= draw_nr(ui);
                        ui.add_space(10.0);
                        r1 |= draw_gate(ui);
                    }
                    if r1 {
                        event = Some(MicViewEvent::DspChanged);
                    }

                    ui.add_space(12.0);

                    // 4. Compressor & De-Esser / Limiter
                    let mut draw_comp = |ui: &mut Ui| -> bool {
                        let mut changed = false;
                        apple_card_frame().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Compressor")
                                            .strong()
                                            .size(13.5)
                                            .color(TEXT_PRIMARY),
                                    );
                                    help_tip(
                                        ui,
                                        "Keeps your voice volume consistent by taming loud callouts and lifting quiet speech. Threshold sets where compression begins, Ratio controls intensity, and Makeup restores overall loudness.",
                                    );
                                    if dsp.compressor.enabled {
                                        ui.label(
                                            RichText::new(format!(
                                                "GR {:.1} dB",
                                                meters.mic_telemetry.compressor_gr_db
                                            ))
                                            .monospace()
                                            .size(10.5)
                                            .color(accent),
                                        );
                                    }
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if apple_toggle(ui, &mut dsp.compressor.enabled, true)
                                            .changed()
                                        {
                                            changed = true;
                                        }
                                    });
                                });
                                ui.add_space(6.0);
                                let sl_w = (ui.available_width() - 154.0).max(65.0);

                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        vec2(66.0, 18.0),
                                        egui::Label::new(
                                            RichText::new("Threshold")
                                                .size(11.5)
                                                .color(TEXT_SECONDARY),
                                        ),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut dsp.compressor.threshold_db,
                                        -45.0..=0.0,
                                        ACCENT_BLUE,
                                        dsp.compressor.enabled,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    value_pill(
                                        ui,
                                        &format!("{:.1} dB", dsp.compressor.threshold_db),
                                        64.0,
                                    );
                                });
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        vec2(66.0, 18.0),
                                        egui::Label::new(
                                            RichText::new("Ratio")
                                                .size(11.5)
                                                .color(TEXT_SECONDARY),
                                        ),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut dsp.compressor.ratio,
                                        1.0..=12.0,
                                        ACCENT_BLUE,
                                        dsp.compressor.enabled,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    value_pill(ui, &format!("{:.1}:1", dsp.compressor.ratio), 64.0);
                                });
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        vec2(66.0, 18.0),
                                        egui::Label::new(
                                            RichText::new("Makeup")
                                                .size(11.5)
                                                .color(TEXT_SECONDARY),
                                        ),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut dsp.compressor.makeup_gain_db,
                                        0.0..=12.0,
                                        ACCENT_BLUE,
                                        dsp.compressor.enabled,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    value_pill(
                                        ui,
                                        &format!("+{:.1} dB", dsp.compressor.makeup_gain_db),
                                        64.0,
                                    );
                                });
                            });
                        });
                        changed
                    };

                    let mut draw_deesser = |ui: &mut Ui| -> bool {
                        let mut changed = false;
                        apple_card_frame().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("De-Esser & Limiter")
                                            .strong()
                                            .size(13.5)
                                            .color(TEXT_PRIMARY),
                                    );
                                    help_tip(
                                        ui,
                                        "De-Esser softens harsh 'S' and 'Sh' sibilance (4–9 kHz) for a smoother vocal tone. Limiter caps loud peaks at your ceiling (e.g. -0.5 dB) so shouting never clips or distorts.",
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if apple_toggle(ui, &mut dsp.de_esser.enabled, true)
                                            .changed()
                                        {
                                            changed = true;
                                        }
                                    });
                                });
                                ui.add_space(6.0);
                                let sl_w = (ui.available_width() - 154.0).max(65.0);

                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        vec2(66.0, 18.0),
                                        egui::Label::new(
                                            RichText::new("De-Esser")
                                                .size(11.5)
                                                .color(TEXT_SECONDARY),
                                        ),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut dsp.de_esser.amount,
                                        0.0..=1.0,
                                        ACCENT_BLUE,
                                        dsp.de_esser.enabled,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    value_pill(
                                        ui,
                                        &format!("{}%", (dsp.de_esser.amount * 100.0).round() as i32),
                                        64.0,
                                    );
                                });
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        vec2(66.0, 18.0),
                                        egui::Label::new(
                                            RichText::new("Sibilance")
                                                .size(11.5)
                                                .color(TEXT_SECONDARY),
                                        ),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut dsp.de_esser.freq_hz,
                                        4000.0..=9500.0,
                                        ACCENT_BLUE,
                                        dsp.de_esser.enabled,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    value_pill(
                                        ui,
                                        &format!("{:.1} kHz", dsp.de_esser.freq_hz / 1000.0),
                                        64.0,
                                    );
                                });
                                ui.horizontal(|ui| {
                                    if apple_toggle(ui, &mut dsp.limiter.enabled, true).changed() {
                                        changed = true;
                                    }
                                    ui.label(
                                        RichText::new("Limiter").size(11.5).color(TEXT_SECONDARY),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut dsp.limiter.ceiling_db,
                                        -6.0..=0.0,
                                        ACCENT_BLUE,
                                        dsp.limiter.enabled,
                                        (sl_w - 22.0).max(56.0),
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    value_pill(
                                        ui,
                                        &format!("{:.1} dB", dsp.limiter.ceiling_db),
                                        64.0,
                                    );
                                });
                            });
                        });
                        changed
                    };

                    let mut r2 = false;
                    if two_col {
                        ui.columns(2, |cols| {
                            r2 |= draw_comp(&mut cols[0]);
                            r2 |= draw_deesser(&mut cols[1]);
                        });
                    } else {
                        r2 |= draw_comp(ui);
                        ui.add_space(10.0);
                        r2 |= draw_deesser(ui);
                    }
                    if r2 {
                        event = Some(MicViewEvent::DspChanged);
                    }

                    // 5. 10-Band Parametric EQ
                    if ui_state.show_eq {
                        ui.add_space(12.0);
                        if let Some(eq_ev) = render_parametric_eq(
                            ui,
                            &mut ui_state.eq_state,
                            &mut dsp.eq,
                            accent,
                            presets,
                            active_preset_name,
                            "mic",
                        ) {
                            event = Some(match eq_ev {
                                EqEvent::Changed => MicViewEvent::EqChanged,
                                EqEvent::ApplyPreset(id) => MicViewEvent::ApplyPreset(id),
                                EqEvent::SavePreset(name) => MicViewEvent::SavePreset(name),
                            });
                        }
                    }
                });
            });
        });

    event
}
