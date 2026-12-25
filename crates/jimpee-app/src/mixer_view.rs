use crate::theme::*;
use crate::widgets::*;
use audio_core::{
    AudioDeviceInfo, AudioSessionInfo, ChannelId, DeviceFlow, EqPreset, JimpeeConfig, MeterSnapshot,
};
use egui::{
    pos2, vec2, Align, Color32, CornerRadius, Id, Layout, Rect, RichText, Sense, Stroke, Ui,
};

#[derive(Debug, Clone)]
pub enum MixerEvent {
    ConfigChanged {
        restart_engine: bool,
    },
    ApplyPreset(ChannelId, String),
    RouteApp {
        pid: u32,
        process_name: String,
        channel: Option<ChannelId>,
    },
    OpenChannel(ChannelId),
    SetDefaultOutput(String),
}

#[derive(Default)]
pub struct MixerUiState {
    dragging_app: Option<(u32, String, String, Option<ChannelId>)>,
    last_strip_rects: Vec<(ChannelId, Rect)>,
}

pub fn render_mixer_view(
    ui: &mut Ui,
    ui_state: &mut MixerUiState,
    config: &mut JimpeeConfig,
    devices: &[AudioDeviceInfo],
    sessions: &[AudioSessionInfo],
    meters: &MeterSnapshot,
    presets: &[EqPreset],
) -> Vec<MixerEvent> {
    let mut events = Vec::new();

    let render_devices: Vec<&AudioDeviceInfo> = devices
        .iter()
        .filter(|d| d.flow == DeviceFlow::Render && !d.is_virtual)
        .collect();
    let capture_devices: Vec<&AudioDeviceInfo> = devices
        .iter()
        .filter(|d| d.flow == DeviceFlow::Capture && !d.is_virtual)
        .collect();

    let avail = ui.available_size();
    let chatmix_h = 58.0;
    let strips_h = (avail.y - chatmix_h - 12.0).max(340.0);
    let gap = 10.0;
    let mic_extra_gap = 6.0;
    let total_gaps = gap * 5.0 + mic_extra_gap;
    let col_w = ((avail.x - total_gaps - 12.0) / 6.0).max(114.0);
    let total_strips_w = col_w * 6.0 + total_gaps;

    let mut strip_rects: Vec<(ChannelId, Rect)> = Vec::with_capacity(6);
    let pointer_pos = ui.ctx().pointer_interact_pos();
    let hovered_drop_channel: Option<ChannelId> =
        if let (Some(_), Some(pos)) = (&ui_state.dragging_app, pointer_pos) {
            ui_state
                .last_strip_rects
                .iter()
                .find(|(ch, r)| *ch != ChannelId::Mic && r.contains(pos))
                .map(|(ch, _)| *ch)
        } else {
            None
        };

    // 6 Sober Apple-Style Channel Strip Cards (horizontally scrollable on narrow windows so Mic never clips)
    let needs_hscroll = total_strips_w > avail.x + 2.0;
    let mut draw_strips = |ui: &mut Ui,
                           strip_rects: &mut Vec<(ChannelId, Rect)>,
                           events: &mut Vec<MixerEvent>| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;

            for (idx, ch) in ChannelId::ALL.iter().copied().enumerate() {
                if idx == 5 {
                    ui.add_space(gap + mic_extra_gap);
                } else if idx > 0 {
                    ui.add_space(gap);
                }

                let accent = channel_color(ch);
                let is_master = ch == ChannelId::Master;
                let is_mic = ch == ChannelId::Mic;
                let is_drop_target = hovered_drop_channel == Some(ch) && !is_mic;

                let (cur_dev_id, cur_vol, cur_muted, cur_preset) = {
                    let st = config.channels.entry(ch).or_default();
                    (
                        st.device_id.clone(),
                        st.volume,
                        st.muted,
                        st.preset_name.clone(),
                    )
                };
                let master_dev_id = config
                    .channels
                    .get(&ChannelId::Master)
                    .and_then(|m| m.device_id.clone());

                let strip_resp = egui::Frame::new()
                    .fill(if is_drop_target {
                        Color32::from_rgb(28, 32, 40)
                    } else {
                        BG_PANEL
                    })
                    .stroke(Stroke::new(
                        if is_drop_target { 1.6_f32 } else { 1.0_f32 },
                        if is_drop_target {
                            accent
                        } else {
                            BORDER_HAIRLINE
                        },
                    ))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        let inner_w = (col_w - 20.0).max(94.0);
                        let inner_h = (strips_h - 20.0).max(320.0);
                        ui.set_min_size(vec2(inner_w, inner_h));
                        ui.set_max_size(vec2(inner_w, inner_h));

                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 6.0;

                            // 1. Clean Sober Header: Subtle Accent Icon + Title Case Name + DSP Shortcut
                            ui.horizontal(|ui| {
                                let (icon_rect, _) =
                                    ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
                                draw_channel_icon(ui.painter(), icon_rect.center(), ch, accent);
                                ui.add_space(2.0);
                                ui.label(
                                    RichText::new(channel_title(ch))
                                        .color(TEXT_PRIMARY)
                                        .strong()
                                        .size(13.5),
                                );

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let clicked = if is_master {
                                        gear_circle_button(ui, "Settings").clicked()
                                    } else {
                                        chevron_circle_button(ui, "Open EQ & Effects").clicked()
                                    };
                                    if clicked {
                                        events.push(MixerEvent::OpenChannel(ch));
                                    }
                                });
                            });

                            // 2. Clean Device & Preset Selectors (Compact, Quiet)
                            let dev_list = if is_mic {
                                &capture_devices
                            } else {
                                &render_devices
                            };
                            let effective_id = cur_dev_id.clone().or_else(|| {
                                if !is_master && !is_mic {
                                    master_dev_id.clone()
                                } else {
                                    None
                                }
                            });
                            let active_dev_name = effective_id
                                .as_deref()
                                .and_then(|id| dev_list.iter().find(|d| d.id == id))
                                .or_else(|| dev_list.iter().find(|d| d.is_default))
                                .or_else(|| dev_list.first())
                                .map(|d| truncate_end(&d.name, 16))
                                .unwrap_or_else(|| {
                                    if is_mic {
                                        "Default Mic".into()
                                    } else {
                                        "Default Output".into()
                                    }
                                });

                            let mut picked_dev: Option<Option<String>> = None;
                            egui::ComboBox::from_id_salt(("dev_combo", ch))
                                .selected_text(
                                    RichText::new(&active_dev_name)
                                        .size(11.0)
                                        .color(TEXT_SECONDARY),
                                )
                                .width(inner_w)
                                .show_ui(ui, |ui| {
                                    let def_label = if is_master {
                                        "System Default Output"
                                    } else if is_mic {
                                        "System Default Mic"
                                    } else {
                                        "Follow Master Output"
                                    };
                                    if ui
                                        .selectable_label(cur_dev_id.is_none(), def_label)
                                        .clicked()
                                    {
                                        picked_dev = Some(None);
                                    }
                                    for d in dev_list {
                                        let sel = cur_dev_id.as_deref() == Some(d.id.as_str());
                                        if ui.selectable_label(sel, &d.name).clicked() {
                                            picked_dev = Some(Some(d.id.clone()));
                                        }
                                    }
                                });

                            if let Some(new_dev) = picked_dev {
                                if let Some(st) = config.channels.get_mut(&ch) {
                                    st.device_id = new_dev.clone();
                                    if !is_master && !is_mic {
                                        st.linked_output = new_dev.is_none();
                                    }
                                }
                                if is_master {
                                    config.streamer_mode.personal_device_id = new_dev.clone();
                                    if let Some(dev_id) = new_dev {
                                        events.push(MixerEvent::SetDefaultOutput(dev_id));
                                    }
                                }
                                events.push(MixerEvent::ConfigChanged {
                                    restart_engine: true,
                                });
                            }

                            if !is_master {
                                let cat = ch.label().to_lowercase();
                                egui::ComboBox::from_id_salt(("preset_combo", ch))
                                    .selected_text(
                                        RichText::new(truncate_end(&cur_preset, 15))
                                            .size(10.8)
                                            .color(TEXT_MUTED),
                                    )
                                    .width(inner_w)
                                    .show_ui(ui, |ui| {
                                        for p in presets.iter().filter(|p| {
                                            p.category == "all" || p.category == cat || !p.built_in
                                        }) {
                                            if ui
                                                .selectable_label(cur_preset == p.name, &p.name)
                                                .clicked()
                                            {
                                                events.push(MixerEvent::ApplyPreset(
                                                    ch,
                                                    p.id.clone(),
                                                ));
                                            }
                                        }
                                    });
                            } else {
                                // Subtle spacer so Master's fader aligns cleanly with all other strips
                                ui.allocate_exact_size(vec2(inner_w, 22.0), Sense::hover());
                            }

                            // Subtle divider
                            let (div_r, _) =
                                ui.allocate_exact_size(vec2(inner_w, 1.0), Sense::hover());
                            ui.painter().line_segment(
                                [
                                    pos2(div_r.left(), div_r.top()),
                                    pos2(div_r.right(), div_r.top()),
                                ],
                                Stroke::new(1.0_f32, BORDER_HAIRLINE),
                            );

                            // 3. Fader + Percentage + Mute
                            let apps_h = 114.0;
                            let fader_zone_h = (inner_h - 102.0 - apps_h).max(150.0);
                            let peak = meters.peaks.get(&ch).copied().unwrap_or(0.0);
                            let streamer = config.streamer_mode.enabled;
                            let ch_state = config.channels.entry(ch).or_default();

                            ui.allocate_ui(vec2(inner_w, fader_zone_h), |ui| {
                                ui.vertical_centered(|ui| {
                                    let fader_h = (fader_zone_h - 62.0).max(96.0);

                                    if streamer {
                                        // Dual live Personal % | Stream % readouts in Streamer Mode
                                        ui.horizontal(|ui| {
                                            let pad = ((inner_w - 76.0) * 0.5).max(0.0);
                                            ui.add_space(pad);
                                            let p_str = if ch_state.muted {
                                                "Mute".to_string()
                                            } else {
                                                format!(
                                                    "{}%",
                                                    (ch_state.volume * 100.0).round() as i32
                                                )
                                            };
                                            let s_str = if ch_state.stream_muted {
                                                "Mute".to_string()
                                            } else {
                                                format!(
                                                    "{}%",
                                                    (ch_state.stream_volume * 100.0).round() as i32
                                                )
                                            };
                                            ui.add_sized(
                                                vec2(34.0, 14.0),
                                                egui::Label::new(
                                                    RichText::new(p_str)
                                                        .monospace()
                                                        .size(9.8)
                                                        .color(if ch_state.muted {
                                                            DANGER_RED
                                                        } else {
                                                            TEXT_SECONDARY
                                                        }),
                                                ),
                                            );
                                            ui.add_space(6.0);
                                            ui.add_sized(
                                                vec2(34.0, 14.0),
                                                egui::Label::new(
                                                    RichText::new(s_str)
                                                        .monospace()
                                                        .size(9.8)
                                                        .color(if ch_state.stream_muted {
                                                            DANGER_RED
                                                        } else {
                                                            ACCENT_BLUE
                                                        }),
                                                ),
                                            );
                                        });
                                        ui.horizontal(|ui| {
                                            let pad = ((inner_w - 72.0) * 0.5).max(2.0);
                                            ui.add_space(pad);

                                            ui.vertical_centered(|ui| {
                                                ui.label(
                                                    RichText::new("Personal")
                                                        .size(9.0)
                                                        .color(TEXT_MUTED),
                                                );
                                                if apple_vertical_fader(
                                                    ui,
                                                    &mut ch_state.volume,
                                                    peak,
                                                    accent,
                                                    ch_state.muted,
                                                    28.0,
                                                    fader_h - 14.0,
                                                )
                                                .changed()
                                                {
                                                    events.push(MixerEvent::ConfigChanged {
                                                        restart_engine: false,
                                                    });
                                                }
                                                if apple_mute_button(ui, ch_state.muted, true)
                                                    .clicked()
                                                {
                                                    ch_state.muted = !ch_state.muted;
                                                    events.push(MixerEvent::ConfigChanged {
                                                        restart_engine: false,
                                                    });
                                                }
                                            });

                                            ui.add_space(10.0);

                                            ui.vertical_centered(|ui| {
                                                ui.label(
                                                    RichText::new("Stream")
                                                        .size(9.0)
                                                        .color(ACCENT_BLUE),
                                                );
                                                let s_peak = peak * ch_state.stream_volume;
                                                if apple_vertical_fader(
                                                    ui,
                                                    &mut ch_state.stream_volume,
                                                    s_peak,
                                                    ACCENT_BLUE,
                                                    ch_state.stream_muted,
                                                    28.0,
                                                    fader_h - 14.0,
                                                )
                                                .changed()
                                                {
                                                    events.push(MixerEvent::ConfigChanged {
                                                        restart_engine: false,
                                                    });
                                                }
                                                if apple_mute_button(
                                                    ui,
                                                    ch_state.stream_muted,
                                                    true,
                                                )
                                                .clicked()
                                                {
                                                    ch_state.stream_muted = !ch_state.stream_muted;
                                                    events.push(MixerEvent::ConfigChanged {
                                                        restart_engine: false,
                                                    });
                                                }
                                            });
                                        });
                                    } else {
                                        let vol_str = if cur_muted {
                                            "Muted".to_string()
                                        } else {
                                            format!("{}%", (cur_vol * 100.0).round() as i32)
                                        };
                                        ui.label(
                                            RichText::new(vol_str).monospace().size(11.0).color(
                                                if cur_muted {
                                                    DANGER_RED
                                                } else {
                                                    TEXT_SECONDARY
                                                },
                                            ),
                                        );
                                        if apple_vertical_fader(
                                            ui,
                                            &mut ch_state.volume,
                                            peak,
                                            accent,
                                            ch_state.muted,
                                            38.0,
                                            fader_h,
                                        )
                                        .changed()
                                        {
                                            events.push(MixerEvent::ConfigChanged {
                                                restart_engine: false,
                                            });
                                        }
                                        if apple_mute_button(ui, ch_state.muted, false).clicked() {
                                            ch_state.muted = !ch_state.muted;
                                            events.push(MixerEvent::ConfigChanged {
                                                restart_engine: false,
                                            });
                                        }
                                    }
                                });
                            });

                            // 4. Clean Recessed Apps Well (Drop anywhere on strip or well!)
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(if is_drop_target {
                                        if is_master {
                                            "Drop to unassign"
                                        } else {
                                            "Drop to route here"
                                        }
                                    } else if is_master {
                                        "Unassigned"
                                    } else {
                                        "Apps"
                                    })
                                    .size(10.5)
                                    .color(if is_drop_target { accent } else { TEXT_MUTED }),
                                );
                            });

                            let _well_resp = egui::Frame::new()
                                .fill(if is_drop_target {
                                    Color32::from_rgba_unmultiplied(
                                        accent.r(),
                                        accent.g(),
                                        accent.b(),
                                        26,
                                    )
                                } else {
                                    BG_WELL
                                })
                                .stroke(Stroke::new(
                                    1.0_f32,
                                    if is_drop_target {
                                        accent
                                    } else {
                                        BORDER_HAIRLINE
                                    },
                                ))
                                .corner_radius(CornerRadius::same(9))
                                .inner_margin(egui::Margin::same(6))
                                .show(ui, |ui| {
                                    ui.set_min_size(vec2(inner_w - 12.0, 74.0));
                                    ui.set_max_size(vec2(inner_w - 12.0, 74.0));

                                    egui::ScrollArea::vertical()
                                        .id_salt(("apps_scroll", ch))
                                        .show(ui, |ui| {
                                            let ch_sessions: Vec<&AudioSessionInfo> = sessions
                                                .iter()
                                                .filter(|s| match ch {
                                                    ChannelId::Master => {
                                                        !s.is_capture
                                                            && s.assigned_channel.is_none()
                                                    }
                                                    ChannelId::Mic => {
                                                        s.is_capture
                                                            || s.assigned_channel
                                                                == Some(ChannelId::Mic)
                                                    }
                                                    other => {
                                                        !s.is_capture
                                                            && s.assigned_channel == Some(other)
                                                    }
                                                })
                                                .collect();

                                            let (chip_fill, chip_stroke, _) =
                                                channel_chip_style(ch);

                                            for s in ch_sessions {
                                                let pretty = if !s.friendly_app.is_empty() {
                                                    s.friendly_app.clone()
                                                } else {
                                                    title_case_app(&s.display_name)
                                                };
                                                let is_being_dragged = ui_state
                                                    .dragging_app
                                                    .as_ref()
                                                    .is_some_and(|(dpid, dproc, _, _)| {
                                                        *dpid == s.pid && *dproc == s.process_name
                                                    });

                                                let chip = draggable_app_chip(
                                                    ui,
                                                    &AppChipProps {
                                                        name: &pretty,
                                                        accent,
                                                        fill: chip_fill,
                                                        stroke_col: chip_stroke,
                                                        width: inner_w - 14.0,
                                                        draggable: !s.is_capture,
                                                        being_dragged: is_being_dragged,
                                                        info_title: &pretty,
                                                        info_desc: &s.description,
                                                        process_name: &s.process_name,
                                                        pid: s.pid,
                                                        exe_path: &s.exe_path,
                                                    },
                                                );
                                                let resp = chip.response;

                                                if !s.is_capture {
                                                    if resp.drag_started() {
                                                        ui_state.dragging_app = Some((
                                                            s.pid,
                                                            s.process_name.clone(),
                                                            pretty.clone(),
                                                            s.assigned_channel,
                                                        ));
                                                    }
                                                    let popup_id = Id::new((
                                                        "app_route_menu",
                                                        s.pid,
                                                        &s.process_name,
                                                    ));
                                                    if resp.clicked() && !chip.info_hovered {
                                                        ui.memory_mut(|m| m.toggle_popup(popup_id));
                                                    }
                                                    egui::popup_below_widget(
                                                        ui,
                                                        popup_id,
                                                        &resp,
                                                        egui::PopupCloseBehavior::CloseOnClick,
                                                        |ui| {
                                                            ui.set_min_width(136.0);
                                                            for target in
                                                                ChannelId::PLAYBACK_CHANNELS
                                                            {
                                                                let is_cur = s.assigned_channel
                                                                    == Some(target);
                                                                if ui
                                                                    .selectable_label(
                                                                        is_cur,
                                                                        format!(
                                                                            "Route to {}",
                                                                            channel_title(target)
                                                                        ),
                                                                    )
                                                                    .clicked()
                                                                    && !is_cur
                                                                {
                                                                    events.push(
                                                                        MixerEvent::RouteApp {
                                                                            pid: s.pid,
                                                                            process_name: s
                                                                                .process_name
                                                                                .clone(),
                                                                            channel: Some(target),
                                                                        },
                                                                    );
                                                                }
                                                            }
                                                            ui.separator();
                                                            if ui
                                                                .button(
                                                                    RichText::new("Unassign")
                                                                        .color(DANGER_RED),
                                                                )
                                                                .clicked()
                                                            {
                                                                events.push(MixerEvent::RouteApp {
                                                                    pid: s.pid,
                                                                    process_name: s
                                                                        .process_name
                                                                        .clone(),
                                                                    channel: None,
                                                                });
                                                            }
                                                        },
                                                    );
                                                }
                                                ui.add_space(4.0);
                                            }
                                        });
                                });
                        });
                    });

                strip_rects.push((ch, strip_resp.response.rect));
            }
        });
    };

    if needs_hscroll {
        egui::ScrollArea::horizontal()
            .id_salt("mixer_strips_hscroll")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                draw_strips(ui, &mut strip_rects, &mut events);
            });
    } else {
        draw_strips(ui, &mut strip_rects, &mut events);
    }

    // Smooth translucent drag ghost chip following cursor + drop anywhere on a channel strip
    if let Some((pid, proc_name, disp, orig_ch)) = ui_state.dragging_app.clone() {
        let cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));
        if cancel {
            ui_state.dragging_app = None;
        } else {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            let drag_pos = ui
                .ctx()
                .pointer_interact_pos()
                .or_else(|| ui.ctx().pointer_latest_pos());
            if let Some(pointer) = drag_pos {
                let target_accent = hovered_drop_channel
                    .map(channel_color)
                    .unwrap_or(ACCENT_BLUE);
                let p = ui.ctx().layer_painter(egui::LayerId::new(
                    egui::Order::Tooltip,
                    Id::new("drag_app_ghost"),
                ));
                let r = Rect::from_center_size(pointer + vec2(0.0, -18.0), vec2(126.0, 28.0));
                p.rect_filled(
                    r.translate(vec2(0.0, 3.0)),
                    CornerRadius::same(8),
                    Color32::from_black_alpha(110),
                );
                p.rect_filled(r, CornerRadius::same(8), Color32::from_rgb(34, 37, 46));
                p.rect_stroke(
                    r,
                    CornerRadius::same(8),
                    Stroke::new(1.4_f32, target_accent),
                    egui::StrokeKind::Inside,
                );
                p.circle_filled(pos2(r.left() + 12.0, r.center().y), 3.4, target_accent);
                p.text(
                    pos2(r.left() + 22.0, r.center().y),
                    egui::Align2::LEFT_CENTER,
                    truncate_end(&disp, 13),
                    egui::FontId::proportional(11.5),
                    Color32::WHITE,
                );
            }

            if ui.input(|i| i.pointer.any_released() || !i.pointer.primary_down()) {
                if let Some(pointer) = drag_pos {
                    for (ch, rect) in &strip_rects {
                        if *ch != ChannelId::Mic && rect.contains(pointer) {
                            let target = if *ch == ChannelId::Master {
                                None
                            } else {
                                Some(*ch)
                            };
                            if target != orig_ch {
                                events.push(MixerEvent::RouteApp {
                                    pid,
                                    process_name: proc_name.clone(),
                                    channel: target,
                                });
                            }
                            break;
                        }
                    }
                }
                ui_state.dragging_app = None;
            }
        }
    }

    ui_state.last_strip_rects = strip_rects;

    ui.add_space(10.0);

    // 5. Floating Apple Control-Center ChatMix Dock spanning cleanly under Game & Chat
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(col_w + 2.0 + gap);

        let cm_w = (col_w + 2.0) * 2.0 + gap;
        egui::Frame::new()
            .fill(BG_CARD)
            .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(egui::Margin::symmetric(16, 8))
            .show(ui, |ui| {
                let inner_w = (cm_w - 32.0).max(180.0);
                ui.set_width(inner_w);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("ChatMix")
                                .size(11.5)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        help_tip(
                            ui,
                            "Balances volume between Game and Chat in real time. Center keeps both at 100%; slide left to focus on the game, or slide right to hear teammates louder. Double-click to recenter.",
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let status = if config.chatmix.abs() < 0.03 {
                                "Balanced".to_string()
                            } else if config.chatmix < 0.0 {
                                format!("Game +{}%", (-config.chatmix * 100.0).round() as i32)
                            } else {
                                format!("Chat +{}%", (config.chatmix * 100.0).round() as i32)
                            };
                            ui.label(RichText::new(status).size(10.8).color(TEXT_MUTED));
                        });
                    });

                    ui.horizontal(|ui| {
                        let (g_rect, g_resp) =
                            ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
                        draw_channel_icon(
                            ui.painter(),
                            g_rect.center(),
                            ChannelId::Game,
                            channel_color(ChannelId::Game),
                        );
                        if g_resp
                            .on_hover_text("Shift ChatMix toward Game (-20%)")
                            .clicked()
                        {
                            config.chatmix = (config.chatmix - 0.2).clamp(-1.0, 1.0);
                            events.push(MixerEvent::ConfigChanged {
                                restart_engine: false,
                            });
                        }

                        let slider_w = (inner_w - 58.0).max(80.0);
                        let resp = apple_slider(
                            ui,
                            &mut config.chatmix,
                            -1.0..=1.0,
                            ACCENT_BLUE,
                            true,
                            slider_w,
                        );
                        if resp.double_clicked() {
                            config.chatmix = 0.0;
                            events.push(MixerEvent::ConfigChanged {
                                restart_engine: false,
                            });
                        } else if resp.changed() {
                            events.push(MixerEvent::ConfigChanged {
                                restart_engine: false,
                            });
                        }

                        let (c_rect, c_resp) =
                            ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
                        draw_channel_icon(
                            ui.painter(),
                            c_rect.center(),
                            ChannelId::Chat,
                            channel_color(ChannelId::Chat),
                        );
                        if c_resp
                            .on_hover_text("Shift ChatMix toward Chat (+20%)")
                            .clicked()
                        {
                            config.chatmix = (config.chatmix + 0.2).clamp(-1.0, 1.0);
                            events.push(MixerEvent::ConfigChanged {
                                restart_engine: false,
                            });
                        }
                    });
                });
            });
    });

    events
}

fn title_case_app(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut chars = lower.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}
