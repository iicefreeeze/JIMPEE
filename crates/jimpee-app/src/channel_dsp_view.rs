use crate::eq_widget::{render_parametric_eq, EqEvent, EqUiState};
use crate::theme::*;
use crate::widgets::*;
use audio_core::{ChannelId, DriverStatus, EqPreset, MeterSnapshot};
use audio_dsp::ChannelDspConfig;
use egui::{pos2, vec2, Align, Color32, CornerRadius, Layout, Pos2, RichText, Sense, Stroke, Ui};

pub enum ChannelViewEvent {
    DspChanged,
    EqChanged,
    ApplyPreset(String),
    SavePreset(String),
    OpenSettings,
}

/// Explains why EQ & effects do nothing on a channel no virtual cable feeds. Returns true when the
/// user asks for the settings page that fixes it.
fn inactive_effects_banner(ui: &mut Ui, channel: ChannelId, drivers: &DriverStatus) -> bool {
    let name = channel_title(channel);
    let advice = if drivers.virtual_drivers_detected {
        format!("Your virtual cable is not assigned to {name}. Choose it for {name} in Settings to enable them.")
    } else {
        format!("They need a virtual cable. Install one in Settings, then choose {name} for it.")
    };
    let mut open_settings = false;
    apple_card_frame()
        .stroke(Stroke::new(1.0_f32, ACCENT_AMBER))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                status_dot(ui, ACCENT_AMBER, true);
                ui.vertical(|ui| {
                    ui.set_width((ui.available_width() - 130.0).max(160.0));
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(
                        RichText::new(format!("EQ & effects are inactive on {name}"))
                            .strong()
                            .size(13.5)
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{advice} Volume, mute, ChatMix and output device already work."
                        ))
                        .size(11.4)
                        .color(TEXT_SECONDARY),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    open_settings = ui.button("Open Settings").clicked();
                });
            });
        });
    open_settings
}

#[allow(clippy::too_many_arguments)]
pub fn render_channel_dsp_view(
    ui: &mut Ui,
    eq_state: &mut EqUiState,
    channel: ChannelId,
    dsp: &mut ChannelDspConfig,
    drivers: &DriverStatus,
    meters: &MeterSnapshot,
    presets: &[EqPreset],
    active_preset_name: &str,
) -> Option<ChannelViewEvent> {
    let mut event = None;
    let accent = channel_color(channel);
    let cat = channel.label().to_lowercase();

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
                    let two_col = max_w >= 720.0;

                    if !drivers.mapped_endpoints.contains_key(&channel) {
                        if inactive_effects_banner(ui, channel, drivers) {
                            event = Some(ChannelViewEvent::OpenSettings);
                        }
                        ui.add_space(12.0);
                    }

                    if let Some(eq_ev) = render_parametric_eq(
                        ui,
                        eq_state,
                        &mut dsp.eq,
                        accent,
                        presets,
                        active_preset_name,
                        &cat,
                    ) {
                        event = Some(match eq_ev {
                            EqEvent::Changed => ChannelViewEvent::EqChanged,
                            EqEvent::ApplyPreset(id) => ChannelViewEvent::ApplyPreset(id),
                            EqEvent::SavePreset(name) => ChannelViewEvent::SavePreset(name),
                        });
                    }

                    ui.add_space(12.0);

                    // Incoming Chat AI Noise Cancellation Card (Apple Pro Style)
                    if channel == ChannelId::Chat {
                        apple_card_frame().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new("Incoming Chat AI Noise Cancellation")
                                                .strong()
                                                .size(14.0)
                                                .color(TEXT_PRIMARY),
                                        );
                                        help_tip(
                                            ui,
                                            "Makes your teammates' voices crystal clear by removing their background fans, keyboards, and room noise with local RNNoise AI — even if they don't use JIMPEE.",
                                        );
                                        if dsp.ai_noise_cancel.enabled {
                                            let chat_dsp_live = meters
                                                .active_virtual_channels
                                                .contains(&ChannelId::Chat);
                                            if chat_dsp_live {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "· Active · Voice {}%",
                                                        (meters.chat_vad_probability * 100.0)
                                                            .round()
                                                            as i32
                                                    ))
                                                    .size(11.0)
                                                    .color(ACCENT_GREEN),
                                                );
                                            } else {
                                                ui.label(
                                                    RichText::new("· Virtual Cable Needed")
                                                        .size(11.0)
                                                        .color(ACCENT_AMBER),
                                                );
                                            }
                                        }
                                    });
                                    ui.label(
                                        RichText::new(
                                            "Dual-Pass ClearCast AI · Removes teammates' mouse clicks, keyboard, fans & background bleed",
                                        )
                                        .size(11.2)
                                        .color(TEXT_MUTED),
                                    );
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if apple_toggle(ui, &mut dsp.ai_noise_cancel.enabled, true)
                                        .changed()
                                    {
                                        event = Some(ChannelViewEvent::DspChanged);
                                    }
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
                                        let wave_w =
                                            (ui.available_width() * 0.24).clamp(110.0, 180.0);
                                        let (wave_rect, _) = ui
                                            .allocate_exact_size(vec2(wave_w, 36.0), Sense::hover());
                                        if ui.is_rect_visible(wave_rect) {
                                            let p = ui.painter();
                                            let samples = &meters.chat_waveform;
                                            let n = samples.len().max(2);
                                            let mid_y = wave_rect.center().y;
                                            let enabled = dsp.ai_noise_cancel.enabled;
                                            let strength = dsp.ai_noise_cancel.strength;

                                            let pts: Vec<Pos2> = (0..n)
                                                .map(|i| {
                                                    let t = i as f32 / (n - 1) as f32;
                                                    let x = wave_rect.left() + t * wave_rect.width();
                                                    let env = (t * std::f32::consts::PI)
                                                        .sin()
                                                        .powf(1.5);
                                                    let raw =
                                                        samples.get(i).copied().unwrap_or(0.0);
                                                    let live = if raw.is_finite() && raw.abs() > 0.012
                                                    {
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
                                                        accent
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
                                            accent,
                                            dsp.ai_noise_cancel.enabled,
                                            sl_w,
                                        )
                                        .changed()
                                        {
                                            event = Some(ChannelViewEvent::DspChanged);
                                        }
                                        ui.label(RichText::new("Max").size(11.0).color(TEXT_MUTED));
                                    });
                                });
                        });

                        ui.add_space(12.0);
                    }

                    // Row 1: Smart Volume + Bass Boost
                    let mut draw_smart_vol = |ui: &mut Ui| -> bool {
                        let mut changed = false;
                        apple_card_frame().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Smart Volume")
                                            .strong()
                                            .size(13.5)
                                            .color(TEXT_PRIMARY),
                                    );
                                    help_tip(
                                        ui,
                                        "Automatic Gain Control (AGC) that boosts quiet details like footsteps while keeping loud gunshots and explosions comfortable.",
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if apple_toggle(ui, &mut dsp.smart_volume.enabled, true)
                                            .changed()
                                        {
                                            changed = true;
                                        }
                                    });
                                });
                                ui.label(
                                    RichText::new(
                                        "Levels quiet footsteps and loud explosions using RMS AGC",
                                    )
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                                );
                                ui.add_space(8.0);
                                let sl_w = (ui.available_width() - 154.0).max(65.0);
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        vec2(68.0, 18.0),
                                        egui::Label::new(
                                            RichText::new("Intensity")
                                                .size(11.5)
                                                .color(TEXT_SECONDARY),
                                        ),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut dsp.smart_volume.intensity,
                                        0.0..=1.0,
                                        accent,
                                        dsp.smart_volume.enabled,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    value_pill(
                                        ui,
                                        &format!(
                                            "{}%",
                                            (dsp.smart_volume.intensity * 100.0).round() as i32
                                        ),
                                        62.0,
                                    );
                                });
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        vec2(68.0, 18.0),
                                        egui::Label::new(
                                            RichText::new("Max Boost")
                                                .size(11.5)
                                                .color(TEXT_SECONDARY),
                                        ),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut dsp.smart_volume.max_boost_db,
                                        0.0..=16.0,
                                        accent,
                                        dsp.smart_volume.enabled,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    value_pill(
                                        ui,
                                        &format!("+{:.1} dB", dsp.smart_volume.max_boost_db),
                                        62.0,
                                    );
                                });
                            });
                        });
                        changed
                    };

                    let mut draw_bass = |ui: &mut Ui| -> bool {
                        let mut changed = false;
                        apple_card_frame().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Bass Boost")
                                            .strong()
                                            .size(13.5)
                                            .color(TEXT_PRIMARY),
                                    );
                                    help_tip(
                                        ui,
                                        "Enhances sub-bass and low frequencies below 100 Hz for richer explosions and music punch without muddying dialogue.",
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if apple_toggle(ui, &mut dsp.bass_boost.enabled, true)
                                            .changed()
                                        {
                                            changed = true;
                                        }
                                    });
                                });
                                ui.label(
                                    RichText::new(
                                        "Warm sub-bass punch below 100 Hz without muddying mids",
                                    )
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                                );
                                ui.add_space(16.0);
                                let sl_w = (ui.available_width() - 154.0).max(65.0);
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        vec2(68.0, 18.0),
                                        egui::Label::new(
                                            RichText::new("Gain")
                                                .size(11.5)
                                                .color(TEXT_SECONDARY),
                                        ),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut dsp.bass_boost.gain_db,
                                        0.0..=12.0,
                                        accent,
                                        dsp.bass_boost.enabled,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    value_pill(
                                        ui,
                                        &format!("+{:.1} dB", dsp.bass_boost.gain_db),
                                        62.0,
                                    );
                                });
                            });
                        });
                        changed
                    };

                    let mut r1 = false;
                    if two_col {
                        ui.columns(2, |cols| {
                            r1 |= draw_smart_vol(&mut cols[0]);
                            r1 |= draw_bass(&mut cols[1]);
                        });
                    } else {
                        r1 |= draw_smart_vol(ui);
                        ui.add_space(10.0);
                        r1 |= draw_bass(ui);
                    }
                    if r1 {
                        event = Some(ChannelViewEvent::DspChanged);
                    }

                    ui.add_space(12.0);

                    // Row 2: Voice Clarity + Spatial Audio
                    let mut draw_clarity = |ui: &mut Ui| -> bool {
                        let mut changed = false;
                        apple_card_frame().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Voice Clarity")
                                            .strong()
                                            .size(13.5)
                                            .color(TEXT_PRIMARY),
                                    );
                                    help_tip(
                                        ui,
                                        "Boosts vocal presence around 2.8 kHz and trims low-mid boominess so teammates and dialogue cut cleanly through the mix.",
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if apple_toggle(ui, &mut dsp.voice_clarity.enabled, true)
                                            .changed()
                                        {
                                            changed = true;
                                        }
                                    });
                                });
                                ui.label(
                                    RichText::new(
                                        "Enhances vocal intelligibility (2.8 kHz) and trims low-mid mud",
                                    )
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                                );
                                ui.add_space(16.0);
                                let sl_w = (ui.available_width() - 154.0).max(65.0);
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        vec2(68.0, 18.0),
                                        egui::Label::new(
                                            RichText::new("Clarity")
                                                .size(11.5)
                                                .color(TEXT_SECONDARY),
                                        ),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut dsp.voice_clarity.amount,
                                        0.0..=1.0,
                                        accent,
                                        dsp.voice_clarity.enabled,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    value_pill(
                                        ui,
                                        &format!(
                                            "{}%",
                                            (dsp.voice_clarity.amount * 100.0).round() as i32
                                        ),
                                        62.0,
                                    );
                                });
                            });
                        });
                        changed
                    };

                    let mut draw_spatial = |ui: &mut Ui| -> bool {
                        let mut changed = false;
                        apple_card_frame().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Spatial Audio")
                                            .strong()
                                            .size(13.5)
                                            .color(TEXT_PRIMARY),
                                    );
                                    help_tip(
                                        ui,
                                        "Binaural HRTF virtual surround processing that widens stereo imaging and improves directional depth in headphones.",
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if apple_toggle(ui, &mut dsp.spatial_audio.enabled, true)
                                            .changed()
                                        {
                                            changed = true;
                                        }
                                    });
                                });
                                ui.label(
                                    RichText::new(
                                        "Binaural HRTF virtual surround soundstage and externalization",
                                    )
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                                );
                                ui.add_space(8.0);
                                let sl_w = (ui.available_width() - 154.0).max(65.0);
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        vec2(68.0, 18.0),
                                        egui::Label::new(
                                            RichText::new("Immersion")
                                                .size(11.5)
                                                .color(TEXT_SECONDARY),
                                        ),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut dsp.spatial_audio.immersion,
                                        0.0..=1.0,
                                        accent,
                                        dsp.spatial_audio.enabled,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    value_pill(
                                        ui,
                                        &format!(
                                            "{}%",
                                            (dsp.spatial_audio.immersion * 100.0).round() as i32
                                        ),
                                        62.0,
                                    );
                                });
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        vec2(68.0, 18.0),
                                        egui::Label::new(
                                            RichText::new("Distance")
                                                .size(11.5)
                                                .color(TEXT_SECONDARY),
                                        ),
                                    );
                                    if apple_slider(
                                        ui,
                                        &mut dsp.spatial_audio.distance,
                                        0.0..=1.0,
                                        accent,
                                        dsp.spatial_audio.enabled,
                                        sl_w,
                                    )
                                    .changed()
                                    {
                                        changed = true;
                                    }
                                    value_pill(
                                        ui,
                                        &format!(
                                            "{}%",
                                            (dsp.spatial_audio.distance * 100.0).round() as i32
                                        ),
                                        62.0,
                                    );
                                });
                            });
                        });
                        changed
                    };

                    let mut r2 = false;
                    if two_col {
                        ui.columns(2, |cols| {
                            r2 |= draw_clarity(&mut cols[0]);
                            r2 |= draw_spatial(&mut cols[1]);
                        });
                    } else {
                        r2 |= draw_clarity(ui);
                        ui.add_space(10.0);
                        r2 |= draw_spatial(ui);
                    }
                    if r2 {
                        event = Some(ChannelViewEvent::DspChanged);
                    }
                });
            });
        });

    event
}
