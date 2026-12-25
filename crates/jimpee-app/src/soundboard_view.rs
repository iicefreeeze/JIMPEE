use crate::theme::*;
use crate::widgets::*;
use audio_core::{MicApoStatus, SoundClip, SoundboardConfig};
use audio_windows::SoundboardRuntimeState;
use egui::{
    pos2, vec2, Align, Color32, CornerRadius, Layout, Rect, RichText, Sense, Stroke, StrokeKind, Ui,
};

#[derive(Debug, Clone)]
pub enum SoundboardEvent {
    AddSoundsDialog,
    PlayClip(SoundClip),
    StopAll,
    SettingsChanged,
    HotkeysChanged,
    RemoveClip(String),
    ReattachApo,
}

#[derive(Default)]
pub struct SoundboardUiState {
    pub search_query: String,
    pub editing_clip_id: Option<String>,
    pub editing_hotkey_dirty: bool,
}

const PAD_PALETTE: [Color32; 6] = [
    ACCENT_BLUE,
    ACCENT_GREEN,
    ACCENT_CYAN,
    ACCENT_PINK,
    ACCENT_PURPLE,
    ACCENT_AMBER,
];

pub fn pad_color(index: u8) -> Color32 {
    PAD_PALETTE[(index as usize) % PAD_PALETTE.len()]
}

#[allow(clippy::too_many_arguments)]
pub fn render_soundboard_view(
    ui: &mut Ui,
    ui_state: &mut SoundboardUiState,
    cfg: &mut SoundboardConfig,
    runtime: &SoundboardRuntimeState,
    apo_status: &MicApoStatus,
    driver_feedback: &str,
) -> Vec<SoundboardEvent> {
    let mut events = Vec::new();

    // 1. Top Control Bar Card
    apple_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());

        // Row 1: Primary Actions + Live Post-AI-NC Status
        ui.horizontal_wrapped(|ui| {
            let add_btn = egui::Button::new(RichText::new("+ Add Sounds").color(Color32::WHITE))
                .fill(ACCENT_BLUE)
                .corner_radius(CornerRadius::same(8));
            if ui
                .add(add_btn)
                .on_hover_text("Import MP3, WAV, OGG, FLAC or M4A audio clips (or drag & drop files onto JIMPEE).")
                .clicked()
            {
                events.push(SoundboardEvent::AddSoundsDialog);
            }

            let is_playing_any = !runtime.playing_progress.is_empty();
            let stop_fill = if is_playing_any {
                Color32::from_rgba_unmultiplied(DANGER_RED.r(), DANGER_RED.g(), DANGER_RED.b(), 44)
            } else {
                BG_WELL
            };
            let stop_stroke = if is_playing_any {
                Stroke::new(1.0_f32, DANGER_RED)
            } else {
                Stroke::new(1.0_f32, BORDER_HAIRLINE)
            };
            let stop_btn = egui::Button::new(
                RichText::new("Stop All").color(if is_playing_any {
                    DANGER_RED
                } else {
                    TEXT_SECONDARY
                }),
            )
            .fill(stop_fill)
            .stroke(stop_stroke)
            .corner_radius(CornerRadius::same(8));
            if ui
                .add(stop_btn)
                .on_hover_text(format!(
                    "Immediately stop all playing soundboard clips (Global hotkey: {}).",
                    if cfg.stop_hotkey.is_empty() {
                        "None"
                    } else {
                        &cfg.stop_hotkey
                    }
                ))
                .clicked()
            {
                events.push(SoundboardEvent::StopAll);
            }

            ui.add_space(6.0);

            // Live Post-AI-NC Direct Mic APO status
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let sb_live = apo_status.active_live && runtime.apo_soundboard_ready;
                if sb_live {
                    help_tip(
                        ui,
                        "Soundboard audio is injected directly into your physical microphone inside Windows Audio Engine AFTER RNNoise AI Noise Cancellation and Noise Gate — your voice stays clean while sound effects play at full studio quality.",
                    );
                    ui.label(
                        RichText::new("Post-AI-NC Mic Active")
                            .size(11.5)
                            .strong()
                            .color(ACCENT_GREEN),
                    );
                    status_dot(ui, ACCENT_GREEN, true);
                } else {
                    let btn_label = if apo_status.installed {
                        "Update Direct Mic APO"
                    } else {
                        "Enable Direct Mic APO"
                    };
                    if ui
                        .add(
                            egui::Button::new(RichText::new(btn_label).size(11.2).color(ACCENT_CYAN))
                                .fill(Color32::from_rgba_unmultiplied(100, 210, 255, 22))
                                .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(100, 210, 255, 70)))
                                .corner_radius(CornerRadius::same(8)),
                        )
                        .on_hover_text("Updates jimpee_apo.dll so Discord and games hear your Soundboard directly through your microphone (Post-AI-NC, zero virtual cables).")
                        .clicked()
                    {
                        events.push(SoundboardEvent::ReattachApo);
                    }
                    ui.label(
                        RichText::new("APO Update Needed for Mic")
                            .size(11.2)
                            .color(ACCENT_AMBER),
                    );
                    status_dot(ui, ACCENT_AMBER, true);
                }
            });
        });

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);

        // Row 2: Mic Volume, Headphone Monitor, Overlap Toggle
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Mic Output").size(12.0).color(TEXT_SECONDARY));
            help_tip(
                ui,
                "Volume sent to Discord / games through your microphone (mixed AFTER AI Noise Cancellation & Noise Gate so effects are never muffled).",
            );
            if apple_slider(ui, &mut cfg.mic_volume, 0.0..=1.5, ACCENT_BLUE, true, 125.0).changed()
            {
                events.push(SoundboardEvent::SettingsChanged);
            }
            value_pill(
                ui,
                &format!("{}%", (cfg.mic_volume * 100.0).round() as i32),
                48.0,
            );

            ui.add_space(14.0);

            if apple_toggle(ui, &mut cfg.monitor_enabled, true).changed() {
                events.push(SoundboardEvent::SettingsChanged);
            }
            ui.label(RichText::new("Monitor").size(12.0).color(TEXT_SECONDARY));
            help_tip(
                ui,
                "Plays Soundboard clips into your headphones so you can hear what you trigger.",
            );
            if apple_slider(
                ui,
                &mut cfg.monitor_volume,
                0.0..=1.0,
                ACCENT_CYAN,
                cfg.monitor_enabled,
                110.0,
            )
            .changed()
            {
                events.push(SoundboardEvent::SettingsChanged);
            }
            value_pill(
                ui,
                &format!("{}%", (cfg.monitor_volume * 100.0).round() as i32),
                46.0,
            );

            ui.add_space(14.0);

            if apple_toggle(ui, &mut cfg.overlap_sounds, true).changed() {
                events.push(SoundboardEvent::SettingsChanged);
            }
            ui.label(RichText::new("Overlap").size(12.0).color(TEXT_SECONDARY));
            help_tip(
                ui,
                "When ON, triggering a sound layers it over currently playing clips. When OFF (single-shot), each new sound stops the previous one.",
            );

            ui.add_space(14.0);

            if apple_toggle(ui, &mut cfg.normalize_volume, true).changed() {
                events.push(SoundboardEvent::SettingsChanged);
            }
            ui.label(RichText::new("Auto-Level").size(12.0).color(TEXT_SECONDARY));
            help_tip(
                ui,
                "Automatically normalizes downloaded MP3s and soundboard clips to a consistent -14 dBFS loudness with peak protection so quiet and loud clips match without ear-blasting spikes.",
            );
        });

        if !runtime.last_error.is_empty() {
            ui.add_space(6.0);
            ui.label(RichText::new(&runtime.last_error).size(11.2).color(DANGER_RED));
        } else if !driver_feedback.is_empty() {
            ui.add_space(6.0);
            ui.label(RichText::new(driver_feedback).size(11.2).color(ACCENT_CYAN));
        }
    });

    ui.add_space(10.0);

    // 2. Search Bar & Quick Info Strip
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut ui_state.search_query)
                .hint_text("Search soundboard clips...")
                .desired_width(240.0),
        );
        if !ui_state.search_query.is_empty() && ui.button("Clear").clicked() {
            ui_state.search_query.clear();
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format!(
                    "{} clip{}  ·  Drag & drop .mp3 / .wav / .ogg / .flac files anywhere",
                    cfg.clips.len(),
                    if cfg.clips.len() == 1 { "" } else { "s" }
                ))
                .size(11.2)
                .color(TEXT_MUTED),
            );
        });
    });

    ui.add_space(10.0);

    // 3. Inline Clip Editor Card (if a pad's edit icon was clicked)
    if let Some(edit_id) = ui_state.editing_clip_id.clone() {
        if let Some(idx) = cfg.clips.iter().position(|c| c.id == edit_id) {
            let mut close_editor = false;
            let mut remove_this = false;

            apple_card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Edit Sound Pad")
                            .strong()
                            .size(12.5)
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Done").clicked() {
                            close_editor = true;
                        }
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Delete").color(DANGER_RED))
                                    .fill(Color32::from_rgba_unmultiplied(255, 69, 58, 24))
                                    .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 69, 58, 80))),
                            )
                            .clicked()
                        {
                            remove_this = true;
                        }
                    });
                });

                ui.add_space(8.0);
                let clip = &mut cfg.clips[idx];

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Name").size(11.5).color(TEXT_SECONDARY));
                    if ui
                        .add(egui::TextEdit::singleline(&mut clip.name).desired_width(160.0))
                        .changed()
                    {
                        events.push(SoundboardEvent::SettingsChanged);
                    }

                    ui.add_space(10.0);
                    ui.label(RichText::new("Volume").size(11.5).color(TEXT_SECONDARY));
                    if apple_slider(
                        ui,
                        &mut clip.volume,
                        0.0..=1.5,
                        pad_color(clip.color_index),
                        true,
                        105.0,
                    )
                    .changed()
                    {
                        events.push(SoundboardEvent::SettingsChanged);
                    }
                    value_pill(
                        ui,
                        &format!("{}%", (clip.volume * 100.0).round() as i32),
                        46.0,
                    );

                    ui.add_space(10.0);
                    ui.label(RichText::new("Hotkey").size(11.5).color(TEXT_SECONDARY));
                    help_tip(
                        ui,
                        "Global shortcut that triggers this sound even while playing a full-screen game. Examples: F9, Numpad1, Ctrl+Alt+1, Ctrl+Shift+2.",
                    );
                    let hk_resp = ui.add(
                        egui::TextEdit::singleline(&mut clip.hotkey)
                            .hint_text("e.g. Numpad1 or F9")
                            .desired_width(120.0),
                    );
                    if hk_resp.changed() {
                        ui_state.editing_hotkey_dirty = true;
                    }
                    if ui_state.editing_hotkey_dirty
                        && (hk_resp.lost_focus()
                            || ui.input(|i| i.key_pressed(egui::Key::Enter)))
                    {
                        ui_state.editing_hotkey_dirty = false;
                        events.push(SoundboardEvent::HotkeysChanged);
                    }

                    ui.add_space(10.0);
                    ui.label(RichText::new("Tint").size(11.5).color(TEXT_SECONDARY));
                    for (ci, &col) in PAD_PALETTE.iter().enumerate() {
                        let selected = clip.color_index as usize == ci;
                        let (r, resp) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::click());
                        ui.painter().circle_filled(r.center(), 6.5, col);
                        if selected {
                            ui.painter().circle_stroke(
                                r.center(),
                                8.5,
                                Stroke::new(1.5_f32, Color32::WHITE),
                            );
                        }
                        if resp.clicked() {
                            clip.color_index = ci as u8;
                            events.push(SoundboardEvent::SettingsChanged);
                        }
                    }
                });

                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("File: {}", clip.path))
                        .size(10.5)
                        .color(TEXT_MUTED),
                );
            });

            if remove_this {
                let removed = cfg.clips.remove(idx);
                ui_state.editing_clip_id = None;
                ui_state.editing_hotkey_dirty = false;
                events.push(SoundboardEvent::RemoveClip(removed.path));
            } else if close_editor {
                if ui_state.editing_hotkey_dirty {
                    ui_state.editing_hotkey_dirty = false;
                    events.push(SoundboardEvent::HotkeysChanged);
                }
                ui_state.editing_clip_id = None;
            }
            ui.add_space(10.0);
        } else {
            if ui_state.editing_hotkey_dirty {
                ui_state.editing_hotkey_dirty = false;
                events.push(SoundboardEvent::HotkeysChanged);
            }
            ui_state.editing_clip_id = None;
        }
    }

    // 4. Empty State Dropzone OR Responsive Sound Pad Grid
    let query = ui_state.search_query.trim().to_lowercase();
    let visible_indices: Vec<usize> = cfg
        .clips
        .iter()
        .enumerate()
        .filter(|(_, c)| query.is_empty() || c.name.to_lowercase().contains(&query))
        .map(|(i, _)| i)
        .collect();

    if cfg.clips.is_empty() {
        let avail = ui.available_size();
        egui::Frame::new()
            .fill(BG_PANEL)
            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(egui::Margin::same(32))
            .show(ui, |ui| {
                ui.set_min_size(vec2((avail.x - 66.0).max(200.0), (avail.y - 82.0).max(180.0)));
                ui.vertical_centered(|ui| {
                    ui.add_space(36.0);
                    ui.label(
                        RichText::new("Your Soundboard is empty")
                            .size(16.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Drag & drop .mp3, .wav, .ogg, or .flac clips into JIMPEE, or click '+ Add Sounds' above.")
                            .size(12.2)
                            .color(TEXT_SECONDARY),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Clips are mixed POST-AI Noise Cancellation & POST-Gate directly into your microphone — zero virtual cables.")
                            .size(11.3)
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(18.0);
                    if ui
                        .add(
                            egui::Button::new(RichText::new("+ Add Sounds").color(Color32::WHITE))
                                .fill(ACCENT_BLUE)
                                .corner_radius(CornerRadius::same(8))
                                .min_size(vec2(140.0, 34.0)),
                        )
                        .clicked()
                    {
                        events.push(SoundboardEvent::AddSoundsDialog);
                    }
                });
            });
        return events;
    }

    if visible_indices.is_empty() {
        apple_card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.add_space(28.0);
                ui.label(
                    RichText::new(format!(
                        "No soundboard clips match '{}'",
                        ui_state.search_query.trim()
                    ))
                    .size(13.5)
                    .color(TEXT_SECONDARY),
                );
                ui.add_space(8.0);
                if ui.button("Clear Search").clicked() {
                    ui_state.search_query.clear();
                }
                ui.add_space(24.0);
            });
        });
        return events;
    }

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let avail_w = ui.available_width();
            let gap = 10.0;
            let cols = ((avail_w / 195.0).floor() as usize).clamp(2, 6);
            let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).max(130.0);
            let card_h = 98.0;

            for row in visible_indices.chunks(cols) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for &clip_idx in row {
                        let clip = &cfg.clips[clip_idx];
                        let accent = pad_color(clip.color_index);
                        let progress = runtime.playing_progress.get(&clip.id).copied();
                        let is_playing = progress.is_some();
                        let is_editing =
                            ui_state.editing_clip_id.as_deref() == Some(clip.id.as_str());

                        let (rect, resp) =
                            ui.allocate_exact_size(vec2(card_w, card_h), Sense::click());

                        // Top-right edit trigger hit area (24x24)
                        let edit_rect = Rect::from_min_size(
                            pos2(rect.max.x - 30.0, rect.min.y + 8.0),
                            vec2(22.0, 22.0),
                        );
                        let edit_hovered = resp.hover_pos().is_some_and(|p| edit_rect.contains(p));

                        let bg = if is_playing {
                            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 34)
                        } else if resp.hovered() && !edit_hovered {
                            Color32::from_rgb(35, 38, 45)
                        } else {
                            BG_CARD
                        };
                        let border_col = if is_playing || is_editing {
                            accent
                        } else if resp.hovered() {
                            BORDER_STRONG
                        } else {
                            BORDER_HAIRLINE
                        };

                        let p = ui.painter();
                        p.rect(
                            rect,
                            CornerRadius::same(12),
                            bg,
                            Stroke::new(if is_playing { 1.5_f32 } else { 1.0_f32 }, border_col),
                            StrokeKind::Inside,
                        );

                        // Top left accent indicator dot
                        let dot_center = pos2(rect.min.x + 15.0, rect.min.y + 19.0);
                        if is_playing {
                            p.circle_filled(
                                dot_center,
                                6.5,
                                Color32::from_rgba_unmultiplied(
                                    accent.r(),
                                    accent.g(),
                                    accent.b(),
                                    55,
                                ),
                            );
                        }
                        p.circle_filled(dot_center, 3.8, accent);

                        // Top-right 3-dots edit button
                        p.circle_filled(
                            edit_rect.center(),
                            10.0,
                            if edit_hovered || is_editing {
                                Color32::from_rgba_unmultiplied(255, 255, 255, 22)
                            } else {
                                Color32::from_rgba_unmultiplied(255, 255, 255, 8)
                            },
                        );
                        let dot_col = if edit_hovered || is_editing {
                            TEXT_PRIMARY
                        } else {
                            TEXT_MUTED
                        };
                        for dx in [-3.5_f32, 0.0, 3.5] {
                            p.circle_filled(
                                pos2(edit_rect.center().x + dx, edit_rect.center().y),
                                1.2,
                                dot_col,
                            );
                        }

                        // Clip title (truncated cleanly to fit card width)
                        let max_chars = ((card_w - 28.0) / 7.5).floor().max(10.0) as usize;
                        let title = if clip.name.chars().count() > max_chars {
                            let mut s: String = clip.name.chars().take(max_chars - 1).collect();
                            s.push('…');
                            s
                        } else {
                            clip.name.clone()
                        };
                        p.text(
                            pos2(rect.min.x + 14.0, rect.min.y + 42.0),
                            egui::Align2::LEFT_CENTER,
                            title,
                            egui::FontId::proportional(13.0),
                            TEXT_PRIMARY,
                        );

                        // Bottom metadata row (Hotkey pill + Volume %)
                        let vol_txt = format!("{}%", (clip.volume * 100.0).round() as i32);
                        p.text(
                            pos2(rect.max.x - 12.0, rect.max.y - 18.0),
                            egui::Align2::RIGHT_CENTER,
                            vol_txt,
                            egui::FontId::proportional(10.8),
                            TEXT_MUTED,
                        );

                        if !clip.hotkey.trim().is_empty() {
                            let hk_rect = Rect::from_min_size(
                                pos2(rect.min.x + 12.0, rect.max.y - 26.0),
                                vec2(
                                    (clip.hotkey.len() as f32 * 6.5 + 14.0)
                                        .clamp(32.0, card_w - 58.0),
                                    17.0,
                                ),
                            );
                            p.rect(
                                hk_rect,
                                CornerRadius::same(5),
                                BG_WELL,
                                Stroke::new(1.0_f32, BORDER_HAIRLINE),
                                StrokeKind::Inside,
                            );
                            p.text(
                                hk_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                &clip.hotkey,
                                egui::FontId::proportional(10.0),
                                TEXT_SECONDARY,
                            );
                        } else if is_playing {
                            p.text(
                                pos2(rect.min.x + 14.0, rect.max.y - 18.0),
                                egui::Align2::LEFT_CENTER,
                                "Playing",
                                egui::FontId::proportional(10.8),
                                accent,
                            );
                        }

                        // Live progress bar at bottom edge when playing
                        if let Some(prog) = progress {
                            let bar_rect = Rect::from_min_max(
                                pos2(rect.min.x + 8.0, rect.max.y - 5.0),
                                pos2(rect.max.x - 8.0, rect.max.y - 2.0),
                            );
                            p.rect_filled(bar_rect, CornerRadius::same(2), BG_TRACK);
                            let fill_w = (bar_rect.width() * prog.clamp(0.0, 1.0)).max(4.0);
                            p.rect_filled(
                                Rect::from_min_size(bar_rect.min, vec2(fill_w, bar_rect.height())),
                                CornerRadius::same(2),
                                accent,
                            );
                        }

                        if resp.clicked() {
                            if let Some(pos) = resp.interact_pointer_pos() {
                                if edit_rect.contains(pos) {
                                    if ui_state.editing_hotkey_dirty {
                                        ui_state.editing_hotkey_dirty = false;
                                        events.push(SoundboardEvent::HotkeysChanged);
                                    }
                                    if is_editing {
                                        ui_state.editing_clip_id = None;
                                    } else {
                                        ui_state.editing_clip_id = Some(clip.id.clone());
                                    }
                                } else {
                                    events.push(SoundboardEvent::PlayClip(clip.clone()));
                                }
                            } else {
                                events.push(SoundboardEvent::PlayClip(clip.clone()));
                            }
                        }
                    }
                });
                ui.add_space(gap);
            }
        });

    events
}
