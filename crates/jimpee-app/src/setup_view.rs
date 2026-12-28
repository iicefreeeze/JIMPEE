use crate::theme::*;
use crate::widgets::*;
use audio_core::{
    AudioDeviceInfo, ChannelId, DeviceFlow, DriverStatus, JimpeeConfig, MeterSnapshot,
    MicApoStatus, ReplayMode,
};
use audio_windows::{
    default_physical_capture_device, default_physical_render_device, parse_hotkey,
    ClipsRuntimeState, StudioToolsStatus,
};
use egui::{
    pos2, vec2, Align, Align2, Color32, CornerRadius, FontId, Layout, Rect, RichText, Sense,
    Stroke, StrokeKind, Ui,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SetupStep {
    #[default]
    Audio,
    Clips,
    Preferences,
}

impl SetupStep {
    pub fn index(self) -> usize {
        match self {
            SetupStep::Audio => 0,
            SetupStep::Clips => 1,
            SetupStep::Preferences => 2,
        }
    }

    pub fn next(self) -> Self {
        match self {
            SetupStep::Audio => SetupStep::Clips,
            SetupStep::Clips => SetupStep::Preferences,
            SetupStep::Preferences => SetupStep::Preferences,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            SetupStep::Audio => SetupStep::Audio,
            SetupStep::Clips => SetupStep::Audio,
            SetupStep::Preferences => SetupStep::Clips,
        }
    }
}

#[derive(Debug, Clone)]
pub enum SetupEvent {
    RefreshDevices,
    PreviewMicDevice(Option<String>),
    InstallFfmpeg,
    InstallMicApo(Option<String>),
    InstallDrivers,
    Complete,
    Skip,
}

#[derive(Debug, Clone)]
pub struct SetupUiState {
    pub step: SetupStep,
    pub is_rerun: bool,
    pub selected_output_id: Option<String>,
    pub set_as_windows_default: bool,
    pub selected_mic_id: Option<String>,
    pub original_mic_id: Option<String>,
    pub mic_ai_nc_enabled: bool,
    pub mic_noise_gate_enabled: bool,
    pub clips_enabled: bool,
    pub clips_buffer_seconds: u32,
    pub clips_max_height: u32,
    pub clips_fps: u32,
    pub clips_quality: String,
    pub clips_capture_mic: bool,
    pub clips_separate_tracks: bool,
    pub clips_replay_mode: ReplayMode,
    pub clips_save_hotkey: String,
    pub clips_hotkey_error: String,
    pub start_with_windows: bool,
    pub start_with_windows_touched: bool,
    pub minimize_to_tray: bool,
    pub streamer_mode: bool,
    pub hotkeys_enabled: bool,
}

impl Default for SetupUiState {
    fn default() -> Self {
        Self {
            step: SetupStep::Audio,
            is_rerun: false,
            selected_output_id: None,
            set_as_windows_default: true,
            selected_mic_id: None,
            original_mic_id: None,
            mic_ai_nc_enabled: true,
            mic_noise_gate_enabled: true,
            clips_enabled: false,
            clips_buffer_seconds: 60,
            clips_max_height: 1080,
            clips_fps: 60,
            clips_quality: "Balanced".to_string(),
            clips_capture_mic: true,
            clips_separate_tracks: true,
            clips_replay_mode: ReplayMode::default(),
            clips_save_hotkey: "Ctrl+G".to_string(),
            clips_hotkey_error: String::new(),
            start_with_windows: false,
            start_with_windows_touched: false,
            minimize_to_tray: true,
            streamer_mode: false,
            hotkeys_enabled: true,
        }
    }
}

impl SetupUiState {
    pub fn from_config(
        cfg: &JimpeeConfig,
        devices: &[AudioDeviceInfo],
        start_with_windows: bool,
        is_rerun: bool,
    ) -> Self {
        let configured_out = cfg
            .channels
            .get(&ChannelId::Master)
            .and_then(|c| c.device_id.clone())
            .filter(|id| {
                devices
                    .iter()
                    .any(|d| d.flow == DeviceFlow::Render && !d.is_virtual && d.id == *id)
            });
        let selected_output_id =
            configured_out.or_else(|| default_physical_render_device(devices).map(|d| d.id));

        let original_mic_id = cfg
            .channels
            .get(&ChannelId::Mic)
            .and_then(|c| c.device_id.clone());
        let configured_mic = original_mic_id.clone().filter(|id| {
            devices
                .iter()
                .any(|d| d.flow == DeviceFlow::Capture && !d.is_virtual && d.id == *id)
        });
        let selected_mic_id =
            configured_mic.or_else(|| default_physical_capture_device(devices).map(|d| d.id));

        Self {
            step: SetupStep::Audio,
            is_rerun,
            selected_output_id,
            set_as_windows_default: true,
            selected_mic_id,
            original_mic_id,
            mic_ai_nc_enabled: cfg.mic_dsp.ai_noise_cancel.enabled,
            mic_noise_gate_enabled: cfg.mic_dsp.noise_gate.enabled,
            clips_enabled: cfg.clips.enabled,
            clips_buffer_seconds: cfg.clips.buffer_seconds,
            clips_max_height: cfg.clips.max_height,
            clips_fps: cfg.clips.fps,
            clips_quality: if matches!(cfg.clips.quality.as_str(), "Compact" | "Balanced" | "High")
            {
                cfg.clips.quality.clone()
            } else {
                "Balanced".to_string()
            },
            clips_capture_mic: cfg.clips.capture_mic_audio,
            clips_separate_tracks: cfg.clips.separate_audio_tracks,
            clips_replay_mode: cfg.clips.replay_mode,
            clips_save_hotkey: if cfg.clips.save_hotkey.trim().is_empty() {
                "Ctrl+G".to_string()
            } else {
                cfg.clips.save_hotkey.clone()
            },
            clips_hotkey_error: String::new(),
            start_with_windows,
            start_with_windows_touched: false,
            minimize_to_tray: cfg.minimize_to_tray,
            streamer_mode: cfg.streamer_mode.enabled,
            hotkeys_enabled: cfg.hotkeys.enabled,
        }
    }

    pub fn validate_clips_hotkey(&mut self) -> bool {
        if !self.clips_enabled {
            self.clips_hotkey_error.clear();
            return true;
        }
        let trimmed = self.clips_save_hotkey.trim();
        if trimmed.is_empty() || parse_hotkey(trimmed).is_some() {
            self.clips_hotkey_error.clear();
            true
        } else {
            self.clips_hotkey_error = format!(
                "Invalid hotkey '{}' — use '+' between modifier and key (e.g. Ctrl+G).",
                trimmed
            );
            false
        }
    }
}

pub struct SetupViewContext<'a> {
    pub devices: &'a [AudioDeviceInfo],
    pub meters: &'a MeterSnapshot,
    pub driver_status: &'a DriverStatus,
    pub apo_status: &'a MicApoStatus,
    pub studio_tools: &'a StudioToolsStatus,
    pub clips_runtime: &'a ClipsRuntimeState,
    pub clips_busy: bool,
    pub clips_status: &'a str,
    pub clips_error: &'a str,
    pub driver_feedback: &'a str,
    pub bg_busy: bool,
}

pub fn render_setup_view(
    ctx: &egui::Context,
    state: &mut SetupUiState,
    view: &SetupViewContext<'_>,
) -> Vec<SetupEvent> {
    let mut events = Vec::new();

    let render_devices: Vec<&AudioDeviceInfo> = view
        .devices
        .iter()
        .filter(|d| d.flow == DeviceFlow::Render && !d.is_virtual)
        .collect();
    let capture_devices: Vec<&AudioDeviceInfo> = view
        .devices
        .iter()
        .filter(|d| d.flow == DeviceFlow::Capture && !d.is_virtual)
        .collect();

    // 1. Top Header with JIMPEE brand emblem + 3-step progress pills
    egui::TopBottomPanel::top("setup_header")
        .exact_height(74.0)
        .frame(
            egui::Frame::new()
                .fill(BG_TOPBAR)
                .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                .inner_margin(egui::Margin::symmetric(24, 14)),
        )
        .show(ctx, |ui| {
            let max_w = ui.available_width().min(820.0);
            let pad = ((ui.available_width() - max_w) * 0.5).max(0.0);
            ui.horizontal_centered(|ui| {
                if pad > 0.0 {
                    ui.add_space(pad);
                }
                ui.allocate_ui_with_layout(
                    vec2(max_w, ui.available_height()),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        // Brand Emblem
                        let (emblem_r, _) =
                            ui.allocate_exact_size(vec2(30.0, 26.0), Sense::hover());
                        let p = ui.painter();
                        let cx = emblem_r.center().x;
                        let cy = emblem_r.center().y;
                        p.rect_filled(
                            Rect::from_center_size(pos2(cx - 7.0, cy), vec2(3.5, 11.0)),
                            CornerRadius::same(1),
                            TEXT_SECONDARY,
                        );
                        p.rect_filled(
                            Rect::from_center_size(pos2(cx, cy), vec2(3.5, 19.0)),
                            CornerRadius::same(1),
                            ACCENT_BLUE,
                        );
                        p.rect_filled(
                            Rect::from_center_size(pos2(cx + 7.0, cy), vec2(3.5, 14.0)),
                            CornerRadius::same(1),
                            TEXT_SECONDARY,
                        );
                        ui.add_space(4.0);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.label(
                                RichText::new("JIMPEE")
                                    .size(15.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                RichText::new(if state.is_rerun {
                                    "Setup Assistant"
                                } else {
                                    "First-Time Setup"
                                })
                                .size(11.0)
                                .color(TEXT_MUTED),
                            );
                        });

                        // Right-aligned interactive 3-step indicator
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let steps = [
                                (SetupStep::Preferences, "3", "Preferences"),
                                (SetupStep::Clips, "2", "Clips"),
                                (SetupStep::Audio, "1", "Audio"),
                            ];
                            for (i, (step, num, label)) in steps.iter().enumerate() {
                                let is_cur = state.step == *step;
                                let is_done = step.index() < state.step.index();
                                let resp = draw_step_pill(ui, num, label, is_cur, is_done);
                                if resp.clicked() {
                                    if state.step == SetupStep::Clips && *step != SetupStep::Clips {
                                        if state.validate_clips_hotkey() {
                                            state.step = *step;
                                        }
                                    } else {
                                        state.step = *step;
                                    }
                                }
                                if i < steps.len() - 1 {
                                    let (line_r, _) =
                                        ui.allocate_exact_size(vec2(14.0, 2.0), Sense::hover());
                                    let col = if is_done || is_cur {
                                        Color32::from_rgba_unmultiplied(10, 132, 255, 110)
                                    } else {
                                        BORDER_SUBTLE
                                    };
                                    ui.painter().line_segment(
                                        [
                                            pos2(line_r.left(), line_r.center().y),
                                            pos2(line_r.right(), line_r.center().y),
                                        ],
                                        Stroke::new(1.5_f32, col),
                                    );
                                }
                            }
                        });
                    },
                );
            });
        });

    // 2. Pinned Bottom Action Bar (Back/Skip on left, Step status center, Continue/Finish right)
    egui::TopBottomPanel::bottom("setup_footer")
        .exact_height(64.0)
        .frame(
            egui::Frame::new()
                .fill(BG_TOPBAR)
                .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                .inner_margin(egui::Margin::symmetric(24, 12)),
        )
        .show(ctx, |ui| {
            let max_w = ui.available_width().min(820.0);
            let pad = ((ui.available_width() - max_w) * 0.5).max(0.0);
            ui.horizontal_centered(|ui| {
                if pad > 0.0 {
                    ui.add_space(pad);
                }
                ui.allocate_ui_with_layout(
                    vec2(max_w, ui.available_height()),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        // Left button: Skip/Cancel on Step 1, Back on Steps 2-3
                        if state.step == SetupStep::Audio {
                            let skip_label = if state.is_rerun {
                                "Cancel"
                            } else {
                                "Skip setup"
                            };
                            let skip_btn = egui::Button::new(
                                RichText::new(skip_label).size(12.2).color(TEXT_SECONDARY),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(vec2(96.0, 34.0));
                            if ui.add(skip_btn).clicked() {
                                events.push(SetupEvent::Skip);
                            }
                        } else {
                            let back_btn = egui::Button::new(
                                RichText::new("Back").size(12.5).color(TEXT_PRIMARY),
                            )
                            .fill(BG_CARD)
                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(vec2(88.0, 34.0));
                            if ui.add(back_btn).clicked() {
                                state.step = state.step.prev();
                            }
                        }

                        ui.add_space(12.0);
                        if !state.clips_hotkey_error.is_empty() && state.step == SetupStep::Clips {
                            ui.label(
                                RichText::new(&state.clips_hotkey_error)
                                    .size(11.2)
                                    .color(DANGER_RED),
                            );
                        } else {
                            ui.label(
                                RichText::new(format!("Step {} of 3", state.step.index() + 1))
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                        }

                        // Right primary button: Continue or Finish Setup
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if state.step == SetupStep::Preferences {
                                let finish_btn = egui::Button::new(
                                    RichText::new("Finish Setup")
                                        .size(13.0)
                                        .strong()
                                        .color(Color32::WHITE),
                                )
                                .fill(ACCENT_BLUE)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(8))
                                .min_size(vec2(132.0, 36.0));
                                if ui.add(finish_btn).clicked() && state.validate_clips_hotkey() {
                                    events.push(SetupEvent::Complete);
                                }
                            } else {
                                let next_btn = egui::Button::new(
                                    RichText::new("Continue")
                                        .size(13.0)
                                        .strong()
                                        .color(Color32::WHITE),
                                )
                                .fill(ACCENT_BLUE)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(8))
                                .min_size(vec2(118.0, 36.0));
                                if ui.add(next_btn).clicked() {
                                    if state.step == SetupStep::Clips {
                                        if state.validate_clips_hotkey() {
                                            state.step = state.step.next();
                                        }
                                    } else {
                                        state.step = state.step.next();
                                    }
                                }
                            }
                        });
                    },
                );
            });
        });

    // 3. Scrollable Centered Step Content
    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(BG_ROOT)
                .inner_margin(egui::Margin::symmetric(24, 20)),
        )
        .show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let max_w = ui.available_width().min(820.0);
                    let pad = ((ui.available_width() - max_w) * 0.5).max(0.0);
                    ui.horizontal_top(|ui| {
                        if pad > 0.0 {
                            ui.add_space(pad);
                        }
                        ui.allocate_ui_with_layout(
                            vec2(max_w, 0.0),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                ui.set_width(max_w);
                                ui.set_max_width(max_w);
                                match state.step {
                                    SetupStep::Audio => render_step_audio(
                                        ui,
                                        state,
                                        &render_devices,
                                        &capture_devices,
                                        view,
                                        &mut events,
                                    ),
                                    SetupStep::Clips => {
                                        render_step_clips(ui, state, view, &mut events)
                                    }
                                    SetupStep::Preferences => render_step_preferences(
                                        ui,
                                        state,
                                        &render_devices,
                                        &capture_devices,
                                        view,
                                        &mut events,
                                    ),
                                }
                                ui.add_space(12.0);
                            },
                        );
                    });
                });
        });

    events
}

fn render_step_audio(
    ui: &mut Ui,
    state: &mut SetupUiState,
    render_devices: &[&AudioDeviceInfo],
    capture_devices: &[&AudioDeviceInfo],
    view: &SetupViewContext<'_>,
    events: &mut Vec<SetupEvent>,
) {
    let meters = view.meters;
    let bg_busy = view.bg_busy;
    let avail_w = ui.available_width();
    // Heading + Refresh button
    ui.horizontal(|ui| {
        ui.set_width(avail_w);
        ui.allocate_ui_with_layout(
            vec2((avail_w - 138.0).max(200.0), 0.0),
            Layout::top_down(Align::LEFT),
            |ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.label(
                    RichText::new(if state.is_rerun {
                        "Choose your headset & microphone"
                    } else {
                        "Welcome to JIMPEE"
                    })
                    .size(22.0)
                    .strong()
                    .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(
                        "Pick your primary headset and microphone. Everything can be changed later in the Mixer.",
                    )
                    .size(12.5)
                    .color(TEXT_SECONDARY),
                );
            },
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add_enabled(
                    !bg_busy,
                    egui::Button::new(RichText::new("Refresh Devices").size(11.5))
                        .corner_radius(CornerRadius::same(7)),
                )
                .clicked()
            {
                events.push(SetupEvent::RefreshDevices);
            }
        });
    });

    ui.add_space(16.0);

    let two_col = avail_w >= 660.0;
    let col_gap = 14.0;
    let col_w = if two_col {
        (avail_w - col_gap) * 0.5
    } else {
        avail_w
    };
    let max_rows = (render_devices.len() + 1)
        .max(capture_devices.len() + 1)
        .max(2);
    let list_h = if two_col {
        (max_rows as f32 * 39.0).clamp(120.0, 190.0)
    } else {
        190.0
    };

    let orig_item_spacing_x = ui.spacing().item_spacing.x;

    let render_headset_card = |ui: &mut Ui, state: &mut SetupUiState, card_w: f32| {
        ui.allocate_ui_with_layout(
            vec2(card_w, 0.0),
            Layout::top_down(Align::LEFT),
            |ui| {
                ui.spacing_mut().item_spacing.x = orig_item_spacing_x;
                apple_card_frame().show(ui, |ui| {
                    let inner_w = (card_w - 32.0).max(200.0);
                    ui.set_width(inner_w);
                    ui.set_max_width(inner_w);
                    ui.horizontal(|ui| {
                        ui.set_width(inner_w);
                        let (ir, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
                        draw_channel_icon(ui.painter(), ir.center(), ChannelId::Master, ACCENT_BLUE);
                        ui.label(
                            RichText::new("Headset / Output")
                                .size(14.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{} found", render_devices.len()))
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                            );
                        });
                    });
                    ui.allocate_ui_with_layout(
                        vec2(inner_w, if two_col { 30.0 } else { 0.0 }),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.label(
                                RichText::new(
                                    "Where JIMPEE sends all your mixed game, chat, and media audio.",
                                )
                                .size(11.2)
                                .color(TEXT_MUTED),
                            );
                        },
                    );
                    ui.add_space(8.0);

                    egui::ScrollArea::vertical()
                        .id_salt("setup_output_devices_scroll")
                        .min_scrolled_height(if two_col { list_h } else { 80.0 })
                        .max_height(list_h)
                        .auto_shrink([false, !two_col])
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 5.0;
                            if render_devices.is_empty() {
                                ui.label(
                                    RichText::new(
                                        "No physical output devices detected. Plug in your headset and click Refresh Devices.",
                                    )
                                    .size(11.5)
                                    .color(ACCENT_AMBER),
                                );
                            } else {
                                if device_radio_row(
                                    ui,
                                    "Follow Windows Default Output",
                                    None,
                                    state.selected_output_id.is_none(),
                                    ACCENT_BLUE,
                                )
                                .clicked()
                                {
                                    state.selected_output_id = None;
                                }
                                for dev in render_devices {
                                    let selected =
                                        state.selected_output_id.as_deref() == Some(dev.id.as_str());
                                    let badge = if dev.is_default {
                                        Some("Default")
                                    } else {
                                        None
                                    };
                                    if device_radio_row(ui, &dev.name, badge, selected, ACCENT_BLUE)
                                        .clicked()
                                    {
                                        state.selected_output_id = Some(dev.id.clone());
                                    }
                                }
                            }
                        });

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(6.0);
                    ui.allocate_ui_with_layout(
                        vec2(inner_w, if two_col { 38.0 } else { 22.0 }),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            let enabled = state.selected_output_id.is_some();
                            ui.label(
                                RichText::new("Set as Windows default output")
                                    .size(11.6)
                                    .color(if enabled { TEXT_SECONDARY } else { TEXT_MUTED }),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                apple_toggle(ui, &mut state.set_as_windows_default, enabled);
                            });
                        },
                    );
                });
            },
        );
    };

    let render_mic_card = |ui: &mut Ui,
                           state: &mut SetupUiState,
                           card_w: f32,
                           events: &mut Vec<SetupEvent>| {
        ui.allocate_ui_with_layout(
            vec2(card_w, 0.0),
            Layout::top_down(Align::LEFT),
            |ui| {
                ui.spacing_mut().item_spacing.x = orig_item_spacing_x;
                apple_card_frame().show(ui, |ui| {
                    let inner_w = (card_w - 32.0).max(200.0);
                    ui.set_width(inner_w);
                    ui.set_max_width(inner_w);
                    ui.horizontal(|ui| {
                        ui.set_width(inner_w);
                        let (ir, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
                        draw_channel_icon(ui.painter(), ir.center(), ChannelId::Mic, ACCENT_AMBER);
                        ui.label(
                            RichText::new("Microphone")
                                .size(14.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{} found", capture_devices.len()))
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                            );
                        });
                    });
                    ui.allocate_ui_with_layout(
                        vec2(inner_w, if two_col { 30.0 } else { 0.0 }),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.label(
                                RichText::new(
                                    "Your voice input for AI Noise Cancellation, EQ, and Clips.",
                                )
                                .size(11.2)
                                .color(TEXT_MUTED),
                            );
                        },
                    );
                    ui.add_space(8.0);

                    egui::ScrollArea::vertical()
                        .id_salt("setup_mic_devices_scroll")
                        .min_scrolled_height(if two_col { list_h } else { 80.0 })
                        .max_height(list_h)
                        .auto_shrink([false, !two_col])
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 5.0;
                            if capture_devices.is_empty() {
                                ui.label(
                                    RichText::new(
                                        "No physical microphone detected. Connect your mic and click Refresh Devices.",
                                    )
                                    .size(11.5)
                                    .color(ACCENT_AMBER),
                                );
                            } else {
                                if device_radio_row(
                                    ui,
                                    "Follow Windows Default Mic",
                                    None,
                                    state.selected_mic_id.is_none(),
                                    ACCENT_AMBER,
                                )
                                .clicked()
                                    && state.selected_mic_id.is_some()
                                {
                                    state.selected_mic_id = None;
                                    events.push(SetupEvent::PreviewMicDevice(None));
                                }
                                for dev in capture_devices {
                                    let selected =
                                        state.selected_mic_id.as_deref() == Some(dev.id.as_str());
                                    let badge = if dev.is_default {
                                        Some("Default")
                                    } else {
                                        None
                                    };
                                    if device_radio_row(ui, &dev.name, badge, selected, ACCENT_AMBER)
                                        .clicked()
                                        && !selected
                                    {
                                        state.selected_mic_id = Some(dev.id.clone());
                                        events.push(SetupEvent::PreviewMicDevice(Some(
                                            dev.id.clone(),
                                        )));
                                    }
                                }
                            }
                        });

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(6.0);

                    // Live Microphone Input Meter
                    let mic_peak = meters
                        .peaks
                        .get(&ChannelId::Mic)
                        .copied()
                        .unwrap_or(0.0)
                        .max(meters.mic_telemetry.peak)
                        .clamp(0.0, 1.0);
                    ui.allocate_ui_with_layout(
                        vec2(inner_w, if two_col { 38.0 } else { 0.0 }),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.horizontal(|ui| {
                                ui.set_width(inner_w);
                                ui.label(
                                    RichText::new("Live mic test")
                                        .size(11.4)
                                        .color(TEXT_SECONDARY),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let active = mic_peak > 0.015;
                                    ui.label(
                                        RichText::new(if active {
                                            "Signal detected"
                                        } else {
                                            "Speak to test"
                                        })
                                        .size(10.5)
                                        .color(if active { ACCENT_GREEN } else { TEXT_MUTED }),
                                    );
                                    status_dot(
                                        ui,
                                        if active { ACCENT_GREEN } else { TEXT_MUTED },
                                        active,
                                    );
                                });
                            });
                            ui.add_space(4.0);
                            let (bar_r, _) =
                                ui.allocate_exact_size(vec2(inner_w, 8.0), Sense::hover());
                            if ui.is_rect_visible(bar_r) {
                                let p = ui.painter();
                                p.rect_filled(bar_r, CornerRadius::same(4), BG_TRACK);
                                p.rect_stroke(
                                    bar_r,
                                    CornerRadius::same(4),
                                    Stroke::new(1.0_f32, BORDER_HAIRLINE),
                                    StrokeKind::Inside,
                                );
                                // Perceptual curve so quiet voice registers clearly
                                let visual = mic_peak.powf(0.55).clamp(0.0, 1.0);
                                if visual > 0.008 {
                                    let fill_w = (bar_r.width() * visual).max(6.0);
                                    let fill_col = if visual > 0.88 {
                                        DANGER_RED
                                    } else if visual > 0.68 {
                                        ACCENT_AMBER
                                    } else {
                                        ACCENT_GREEN
                                    };
                                    p.rect_filled(
                                        Rect::from_min_size(
                                            bar_r.min,
                                            vec2(fill_w, bar_r.height()),
                                        ),
                                        CornerRadius::same(4),
                                        fill_col,
                                    );
                                }
                            }
                        },
                    );
                });
            },
        );
    };

    if two_col {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = col_gap;
            render_headset_card(ui, state, col_w);
            render_mic_card(ui, state, col_w, events);
        });
    } else {
        render_headset_card(ui, state, col_w);
        ui.add_space(12.0);
        render_mic_card(ui, state, col_w, events);
    }

    ui.add_space(12.0);

    // Quick Microphone DSP Presets
    apple_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new("Microphone Cleanup")
                .size(13.5)
                .strong()
                .color(TEXT_PRIMARY),
        );
        ui.add_space(6.0);
        toggle_option_row(
            ui,
            "AI Noise Cancellation",
            "Suppresses keyboard clicks, PC fans, and background room noise in real time.",
            &mut state.mic_ai_nc_enabled,
            true,
        );
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(4.0);
        toggle_option_row(
            ui,
            "Smart Noise Gate",
            "Automatically mutes your microphone between sentences when you aren't speaking.",
            &mut state.mic_noise_gate_enabled,
            true,
        );
    });
}

fn render_step_clips(
    ui: &mut Ui,
    state: &mut SetupUiState,
    view: &SetupViewContext<'_>,
    events: &mut Vec<SetupEvent>,
) {
    let studio_tools = view.studio_tools;
    let clips_runtime = view.clips_runtime;
    let clips_busy = view.clips_busy;
    let clips_status = view.clips_status;
    let clips_error = view.clips_error;
    ui.label(
        RichText::new("Do you want Instant Replay Clips?")
            .size(22.0)
            .strong()
            .color(TEXT_PRIMARY),
    );
    ui.add_space(2.0);
    ui.label(
        RichText::new(
            "JIMPEE can get ready when you open a game and keep the last minute, so you can save a highlight with a single hotkey.",
        )
        .size(12.5)
        .color(TEXT_SECONDARY),
    );
    ui.add_space(16.0);

    // Master Enable Card
    apple_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            // Circular camera/replay emblem
            let (ic_r, _) = ui.allocate_exact_size(vec2(36.0, 36.0), Sense::hover());
            let p = ui.painter();
            let bg = if state.clips_enabled {
                Color32::from_rgba_unmultiplied(48, 209, 88, 30)
            } else {
                BG_WELL
            };
            let stroke_col = if state.clips_enabled {
                ACCENT_GREEN
            } else {
                BORDER_SUBTLE
            };
            p.circle_filled(ic_r.center(), 17.0, bg);
            p.circle_stroke(ic_r.center(), 17.0, Stroke::new(1.2_f32, stroke_col));
            p.circle_stroke(
                ic_r.center(),
                7.5,
                Stroke::new(
                    1.6_f32,
                    if state.clips_enabled {
                        ACCENT_GREEN
                    } else {
                        TEXT_SECONDARY
                    },
                ),
            );
            p.circle_filled(
                ic_r.center(),
                3.4,
                if state.clips_enabled {
                    ACCENT_GREEN
                } else {
                    TEXT_MUTED
                },
            );

            ui.add_space(6.0);
            let text_w = (ui.available_width() - 56.0).max(180.0);
            ui.vertical(|ui| {
                ui.set_max_width(text_w);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(
                    RichText::new("Enable Instant Replay Clips")
                        .size(14.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(
                        "Hardware GPU encoding (NVENC / AMF / QuickSync) + built-in trimmer & Discord <10 MB export.",
                    )
                    .size(11.5)
                    .color(TEXT_SECONDARY),
                );
            });

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if apple_toggle(ui, &mut state.clips_enabled, true).changed() {
                    state.validate_clips_hotkey();
                }
            });
        });
    });

    ui.add_space(12.0);

    if !state.clips_enabled {
        egui::Frame::new()
            .fill(BG_PANEL)
            .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(egui::Margin::same(18))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    status_dot(ui, TEXT_MUTED, false);
                    ui.label(
                        RichText::new("Instant Replay stays completely off")
                            .size(13.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Zero background GPU or disk usage. Whenever you change your mind, open the Clips tab in the left sidebar and flip it on in one click.",
                    )
                    .size(11.8)
                    .color(TEXT_SECONDARY),
                );
            });
        return;
    }

    // FFmpeg / GPU Encoder Status Banner
    let ffmpeg_ready = studio_tools.ffmpeg_path.is_some();
    egui::Frame::new()
        .fill(BG_PANEL)
        .stroke(Stroke::new(
            1.0_f32,
            if ffmpeg_ready {
                BORDER_HAIRLINE
            } else {
                Color32::from_rgba_unmultiplied(255, 159, 10, 110)
            },
        ))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let row_w = ui.available_width();
            if ffmpeg_ready {
                ui.horizontal_wrapped(|ui| {
                    status_dot(ui, ACCENT_GREEN, true);
                    ui.label(
                        RichText::new("FFmpeg Ready")
                            .size(12.0)
                            .strong()
                            .color(ACCENT_GREEN),
                    );
                    if !clips_runtime.encoder_label.is_empty()
                        && clips_runtime.encoder_label != "Detecting GPU..."
                    {
                        ui.label(
                            RichText::new(format!("·  {}", clips_runtime.encoder_label))
                                .size(11.5)
                                .color(TEXT_SECONDARY),
                        );
                    }
                });
            } else {
                ui.horizontal(|ui| {
                    ui.set_width(row_w);
                    status_dot(ui, ACCENT_AMBER, true);
                    ui.allocate_ui_with_layout(
                        vec2((row_w - 170.0).max(160.0), 0.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.label(
                                RichText::new(
                                    "Portable FFmpeg needed for video capture (no admin required)",
                                )
                                .size(11.8)
                                .color(TEXT_PRIMARY),
                            );
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let btn = egui::Button::new(
                            RichText::new(if clips_busy {
                                "Installing..."
                            } else {
                                "Install FFmpeg Now"
                            })
                            .size(11.5)
                            .color(Color32::WHITE),
                        )
                        .fill(ACCENT_BLUE)
                        .corner_radius(CornerRadius::same(7));
                        if ui.add_enabled(!clips_busy, btn).clicked() {
                            events.push(SetupEvent::InstallFfmpeg);
                        }
                    });
                });
            }
            if !clips_error.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new(clips_error).size(11.0).color(DANGER_RED));
            } else if !clips_status.is_empty() && (clips_busy || !ffmpeg_ready) {
                ui.add_space(4.0);
                ui.label(RichText::new(clips_status).size(11.0).color(ACCENT_CYAN));
            }
        });

    ui.add_space(12.0);

    // Quick Capture Settings Card
    apple_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new("Capture Quality & Hotkey")
                .size(13.5)
                .strong()
                .color(TEXT_PRIMARY),
        );
        ui.add_space(8.0);

        egui::Grid::new("setup_clips_grid")
            .num_columns(2)
            .spacing([18.0, 10.0])
            .show(ui, |ui| {
                ui.label(RichText::new("Get Ready").size(12.0).color(TEXT_SECONDARY));
                ui.horizontal(|ui| {
                    for (mode, label) in [
                        (ReplayMode::WhileGameOpen, "While a game is open"),
                        (ReplayMode::Always, "Always"),
                    ] {
                        if choice_pill(ui, label, state.clips_replay_mode == mode) {
                            state.clips_replay_mode = mode;
                        }
                    }
                });
                ui.end_row();

                // Replay length
                ui.label(
                    RichText::new("Replay Length")
                        .size(12.0)
                        .color(TEXT_SECONDARY),
                );
                ui.horizontal(|ui| {
                    for (secs, label) in [(15, "15s"), (30, "30s"), (60, "60s"), (120, "2 min")] {
                        if choice_pill(ui, label, state.clips_buffer_seconds == secs) {
                            state.clips_buffer_seconds = secs;
                        }
                    }
                });
                ui.end_row();

                // Resolution
                ui.label(RichText::new("Resolution").size(12.0).color(TEXT_SECONDARY));
                ui.horizontal(|ui| {
                    for (h, label) in [(0, "Native"), (1080, "1080p"), (720, "720p")] {
                        if choice_pill(ui, label, state.clips_max_height == h) {
                            state.clips_max_height = h;
                        }
                    }
                });
                ui.end_row();

                // Frame Rate
                ui.label(RichText::new("Frame Rate").size(12.0).color(TEXT_SECONDARY));
                ui.horizontal(|ui| {
                    for (fps, label) in [(30, "30 FPS"), (60, "60 FPS")] {
                        if choice_pill(ui, label, state.clips_fps == fps) {
                            state.clips_fps = fps;
                        }
                    }
                });
                ui.end_row();

                // Quality
                ui.label(RichText::new("Quality").size(12.0).color(TEXT_SECONDARY));
                ui.horizontal(|ui| {
                    for q in ["Compact", "Balanced", "High"] {
                        if choice_pill(ui, q, state.clips_quality == q) {
                            state.clips_quality = q.to_string();
                        }
                    }
                });
                ui.end_row();

                // Save Clip Hotkey
                ui.label(
                    RichText::new("Save Clip Hotkey")
                        .size(12.0)
                        .color(TEXT_SECONDARY),
                );
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut state.clips_save_hotkey)
                            .desired_width(145.0)
                            .hint_text("Ctrl+G"),
                    );
                    if resp.changed() {
                        state.validate_clips_hotkey();
                    }
                    if state.clips_hotkey_error.is_empty() {
                        ui.label(
                            RichText::new("Press in-game to save the last replay")
                                .size(11.0)
                                .color(TEXT_MUTED),
                        );
                    }
                });
                ui.end_row();
            });
    });

    ui.add_space(12.0);

    // Clip Audio & Smart Behavior Card
    apple_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new("Clip Audio & Behavior")
                .size(13.5)
                .strong()
                .color(TEXT_PRIMARY),
        );
        ui.add_space(6.0);
        toggle_option_row(
            ui,
            "Record Microphone in Clips",
            "Captures your processed microphone audio along with game & desktop sound.",
            &mut state.clips_capture_mic,
            true,
        );
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(4.0);
        toggle_option_row(
            ui,
            "Separate Game & Mic Audio Tracks",
            "Lets you mute or rebalance your voice separately inside the built-in Clip Editor.",
            &mut state.clips_separate_tracks,
            state.clips_capture_mic,
        );
    });
}

fn render_step_preferences(
    ui: &mut Ui,
    state: &mut SetupUiState,
    render_devices: &[&AudioDeviceInfo],
    capture_devices: &[&AudioDeviceInfo],
    view: &SetupViewContext<'_>,
    events: &mut Vec<SetupEvent>,
) {
    let driver_status = view.driver_status;
    let apo_status = view.apo_status;
    let driver_feedback = view.driver_feedback;
    let bg_busy = view.bg_busy;
    ui.label(
        RichText::new("Preferences & Finishing Up")
            .size(22.0)
            .strong()
            .color(TEXT_PRIMARY),
    );
    ui.add_space(2.0);
    ui.label(
        RichText::new(
            "Choose how JIMPEE runs with Windows. You can revisit this wizard anytime from Settings.",
        )
        .size(12.5)
        .color(TEXT_SECONDARY),
    );
    ui.add_space(16.0);

    // 1. System & Workflow Preferences Card
    apple_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new("Windows & Workflow")
                .size(13.5)
                .strong()
                .color(TEXT_PRIMARY),
        );
        ui.add_space(6.0);

        if toggle_option_row(
            ui,
            "Start with Windows",
            "Launch JIMPEE automatically when you sign into Windows (no admin rights required).",
            &mut state.start_with_windows,
            true,
        ) {
            state.start_with_windows_touched = true;
        }
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(4.0);

        toggle_option_row(
            ui,
            "Keep Running in System Tray",
            "Closing the window hides JIMPEE to the tray at 0% GPU while audio & hotkeys keep working.",
            &mut state.minimize_to_tray,
            true,
        );
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(4.0);

        toggle_option_row(
            ui,
            "Streamer Mode (Dual Mix)",
            "Adds separate Personal (headset) and Stream (OBS/Discord) faders to every mixer channel.",
            &mut state.streamer_mode,
            true,
        );
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(4.0);

        toggle_option_row(
            ui,
            "Global Keyboard Shortcuts",
            "Enable system-wide hotkeys for ChatMix, Mic/Master Mute, Soundboard, and Clips.",
            &mut state.hotkeys_enabled,
            true,
        );
    });

    ui.add_space(12.0);

    // 2. Optional Pro Audio Integration (Direct Mic APO & Virtual Cable)
    apple_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Pro Audio Integration (Optional)")
                    .size(13.5)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            help_tip(
                ui,
                "Direct Mic APO injects JIMPEE's AI Noise Cancellation, EQ, and Soundboard straight into your physical microphone for Discord & games without needing a virtual cable. You can also set this up later in Settings.",
            );
        });
        ui.add_space(6.0);

        let row_w = ui.available_width();
        ui.horizontal(|ui| {
            ui.set_width(row_w);
            let (dot_col, status_txt) = if apo_status.active_live {
                (ACCENT_GREEN, "Direct Mic APO is active")
            } else if apo_status.installed {
                (ACCENT_CYAN, "Direct Mic APO is installed")
            } else {
                (TEXT_SECONDARY, "Direct Mic APO not enabled yet")
            };
            status_dot(ui, dot_col, apo_status.installed || apo_status.active_live);
            ui.label(RichText::new(status_txt).size(12.0).color(TEXT_PRIMARY));

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !apo_status.installed {
                    let btn = egui::Button::new(
                        RichText::new("Enable Direct Mic APO").size(11.5).color(Color32::WHITE),
                    )
                    .fill(Color32::from_rgb(44, 48, 60))
                    .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                    .corner_radius(CornerRadius::same(7));
                    if ui
                        .add_enabled(!bg_busy, btn)
                        .on_hover_text("Attaches JIMPEE DSP directly to your chosen microphone (Windows UAC prompt)")
                        .clicked()
                    {
                        events.push(SetupEvent::InstallMicApo(state.selected_mic_id.clone()));
                    }
                }
                if !driver_status.virtual_drivers_detected
                    && ui
                        .add_enabled(
                            !bg_busy,
                            egui::Button::new(RichText::new("Install Virtual Cable").size(11.5))
                                .corner_radius(CornerRadius::same(7)),
                        )
                        .clicked()
                {
                    events.push(SetupEvent::InstallDrivers);
                }
            });
        });

        ui.add_space(3.0);
        ui.label(
            RichText::new(
                "Recommended for Discord & Soundboard — lets apps hear your AI-cleaned mic with zero virtual cables (shows one Windows UAC prompt).",
            )
            .size(11.0)
            .color(TEXT_MUTED),
        );

        if !driver_feedback.is_empty() {
            ui.add_space(5.0);
            ui.label(RichText::new(driver_feedback).size(11.0).color(ACCENT_CYAN));
        }
    });

    ui.add_space(12.0);

    // 3. Compact Review Summary Strip
    let output_name = state
        .selected_output_id
        .as_deref()
        .and_then(|id| render_devices.iter().find(|d| d.id == id))
        .map(|d| d.name.as_str())
        .unwrap_or("Windows Default Output");
    let mic_name = state
        .selected_mic_id
        .as_deref()
        .and_then(|id| capture_devices.iter().find(|d| d.id == id))
        .map(|d| d.name.as_str())
        .unwrap_or("Windows Default Mic");
    let clips_summary = if state.clips_enabled {
        let res = match state.clips_max_height {
            0 => "Native",
            720 => "720p",
            _ => "1080p",
        };
        format!(
            "On · {}s · {} {}fps",
            state.clips_buffer_seconds, res, state.clips_fps
        )
    } else {
        "Off (0% GPU)".to_string()
    };
    let startup_summary = match (state.start_with_windows, state.minimize_to_tray) {
        (true, true) => "Auto-start · Tray",
        (true, false) => "Auto-start",
        (false, true) => "Manual · Tray",
        (false, false) => "Manual",
    };

    egui::Frame::new()
        .fill(BG_WELL)
        .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Summary")
                    .size(11.5)
                    .strong()
                    .color(TEXT_SECONDARY),
            );
            ui.add_space(6.0);
            ui.columns(4, |cols| {
                summary_cell(
                    &mut cols[0],
                    "Headset",
                    &truncate_end(output_name, 22),
                    ACCENT_BLUE,
                );
                summary_cell(
                    &mut cols[1],
                    "Microphone",
                    &truncate_end(mic_name, 22),
                    ACCENT_AMBER,
                );
                summary_cell(
                    &mut cols[2],
                    "Clips",
                    &clips_summary,
                    if state.clips_enabled {
                        ACCENT_GREEN
                    } else {
                        TEXT_MUTED
                    },
                );
                summary_cell(&mut cols[3], "System", startup_summary, ACCENT_CYAN);
            });
        });
}

fn summary_cell(ui: &mut Ui, title: &str, value: &str, accent: Color32) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.horizontal(|ui| {
            status_dot(ui, accent, true);
            ui.label(RichText::new(title).size(10.5).color(TEXT_MUTED));
        });
        ui.label(RichText::new(value).size(11.5).strong().color(TEXT_PRIMARY));
    });
}

fn draw_step_pill(
    ui: &mut Ui,
    num: &str,
    label: &str,
    active: bool,
    completed: bool,
) -> egui::Response {
    let text = format!("{num}  {label}");
    let width = (text.chars().count() as f32 * 6.8 + 26.0).max(76.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if active {
            Color32::from_rgba_unmultiplied(10, 132, 255, 36)
        } else if completed {
            Color32::from_rgba_unmultiplied(48, 209, 88, 22)
        } else if resp.hovered() {
            Color32::from_rgb(38, 40, 48)
        } else {
            BG_WELL
        };
        let border = if active {
            ACCENT_BLUE
        } else if completed {
            Color32::from_rgba_unmultiplied(48, 209, 88, 120)
        } else {
            BORDER_HAIRLINE
        };
        p.rect_filled(rect, CornerRadius::same(14), bg);
        p.rect_stroke(
            rect,
            CornerRadius::same(14),
            Stroke::new(1.0_f32, border),
            StrokeKind::Inside,
        );

        let badge_c = pos2(rect.left() + 14.0, rect.center().y);
        if completed {
            p.circle_filled(badge_c, 6.5, ACCENT_GREEN);
            // Crisp checkmark
            let s = Stroke::new(1.5_f32, Color32::WHITE);
            p.line_segment(
                [
                    pos2(badge_c.x - 3.0, badge_c.y),
                    pos2(badge_c.x - 0.8, badge_c.y + 2.4),
                ],
                s,
            );
            p.line_segment(
                [
                    pos2(badge_c.x - 0.8, badge_c.y + 2.4),
                    pos2(badge_c.x + 3.2, badge_c.y - 2.4),
                ],
                s,
            );
        } else {
            let circle_col = if active { ACCENT_BLUE } else { BORDER_SUBTLE };
            p.circle_filled(badge_c, 6.5, circle_col);
            p.text(
                badge_c,
                Align2::CENTER_CENTER,
                num,
                FontId::proportional(9.5),
                if active {
                    Color32::WHITE
                } else {
                    TEXT_SECONDARY
                },
            );
        }

        p.text(
            pos2(rect.left() + 26.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(11.5),
            if active || completed {
                TEXT_PRIMARY
            } else {
                TEXT_SECONDARY
            },
        );
    }
    resp
}

fn device_radio_row(
    ui: &mut Ui,
    name: &str,
    badge: Option<&str>,
    selected: bool,
    accent: Color32,
) -> egui::Response {
    let w = ui.available_width().max(1.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 34.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if selected {
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 28)
        } else if resp.hovered() {
            Color32::from_rgb(36, 39, 47)
        } else {
            BG_WELL
        };
        let border = if selected {
            accent
        } else if resp.hovered() {
            BORDER_STRONG
        } else {
            BORDER_HAIRLINE
        };

        p.rect_filled(rect, CornerRadius::same(8), bg);
        p.rect_stroke(
            rect,
            CornerRadius::same(8),
            Stroke::new(if selected { 1.3_f32 } else { 1.0_f32 }, border),
            StrokeKind::Inside,
        );

        // Radio indicator circle
        let rc = pos2(rect.left() + 15.0, rect.center().y);
        if selected {
            p.circle_filled(rc, 6.0, accent);
            p.circle_filled(rc, 2.5, Color32::WHITE);
        } else {
            p.circle_stroke(rc, 5.5, Stroke::new(1.3_f32, BORDER_STRONG));
        }

        let badge_w = if badge.is_some() { 54.0 } else { 0.0 };
        let text_max_x = (rect.right() - 10.0 - badge_w).max(rect.left() + 40.0);
        let clip = Rect::from_min_max(
            pos2(rect.left() + 28.0, rect.top()),
            pos2(text_max_x, rect.bottom()),
        );
        p.with_clip_rect(clip).text(
            pos2(rect.left() + 29.0, rect.center().y),
            Align2::LEFT_CENTER,
            name,
            FontId::proportional(11.8),
            if selected {
                Color32::WHITE
            } else {
                TEXT_PRIMARY
            },
        );

        if let Some(b) = badge {
            let b_rect = Rect::from_min_max(
                pos2(rect.right() - 56.0, rect.center().y - 9.0),
                pos2(rect.right() - 8.0, rect.center().y + 9.0),
            );
            p.rect_filled(
                b_rect,
                CornerRadius::same(5),
                Color32::from_rgba_unmultiplied(255, 255, 255, 14),
            );
            p.text(
                b_rect.center(),
                Align2::CENTER_CENTER,
                b,
                FontId::proportional(9.5),
                TEXT_SECONDARY,
            );
        }
    }
    resp.on_hover_text(name)
}

fn choice_pill(ui: &mut Ui, label: &str, selected: bool) -> bool {
    let btn = egui::Button::new(RichText::new(label).size(11.6).color(if selected {
        Color32::WHITE
    } else {
        TEXT_SECONDARY
    }))
    .fill(if selected { ACCENT_BLUE } else { BG_WELL })
    .stroke(Stroke::new(
        1.0_f32,
        if selected { ACCENT_BLUE } else { BORDER_SUBTLE },
    ))
    .corner_radius(CornerRadius::same(7))
    .min_size(vec2(58.0, 26.0));
    ui.add(btn).clicked()
}

fn toggle_option_row(
    ui: &mut Ui,
    title: &str,
    description: &str,
    value: &mut bool,
    enabled: bool,
) -> bool {
    let mut changed = false;
    let row_w = ui.available_width();
    let text_w = (row_w - 54.0).max(160.0);
    ui.horizontal(|ui| {
        ui.set_width(row_w);
        ui.allocate_ui_with_layout(vec2(text_w, 0.0), Layout::top_down(Align::LEFT), |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(title).size(12.5).strong().color(if enabled {
                TEXT_PRIMARY
            } else {
                TEXT_MUTED
            }));
            ui.label(RichText::new(description).size(11.2).color(if enabled {
                TEXT_MUTED
            } else {
                Color32::from_rgb(76, 80, 92)
            }));
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if apple_toggle(ui, value, enabled).changed() {
                changed = true;
            }
        });
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_devices() -> Vec<AudioDeviceInfo> {
        vec![
            AudioDeviceInfo {
                id: "virt-game".into(),
                name: "JIMPEE Game (Virtual)".into(),
                flow: DeviceFlow::Render,
                is_default: false,
                is_virtual: true,
                suggested_channel: Some(ChannelId::Game),
            },
            AudioDeviceInfo {
                id: "headset-1".into(),
                name: "HyperX Cloud II".into(),
                flow: DeviceFlow::Render,
                is_default: true,
                is_virtual: false,
                suggested_channel: None,
            },
            AudioDeviceInfo {
                id: "speakers-1".into(),
                name: "Realtek Speakers".into(),
                flow: DeviceFlow::Render,
                is_default: false,
                is_virtual: false,
                suggested_channel: None,
            },
            AudioDeviceInfo {
                id: "mic-1".into(),
                name: "Shure MV7".into(),
                flow: DeviceFlow::Capture,
                is_default: true,
                is_virtual: false,
                suggested_channel: None,
            },
        ]
    }

    #[test]
    fn setup_state_preselects_default_physical_devices() {
        let cfg = JimpeeConfig::default();
        let devs = sample_devices();
        let st = SetupUiState::from_config(&cfg, &devs, false, false);
        assert_eq!(st.step, SetupStep::Audio);
        assert!(!st.is_rerun);
        assert_eq!(st.selected_output_id.as_deref(), Some("headset-1"));
        assert_eq!(st.selected_mic_id.as_deref(), Some("mic-1"));
        assert!(!st.clips_enabled);
        assert_eq!(st.clips_buffer_seconds, 60);
        assert_eq!(st.clips_replay_mode, ReplayMode::WhileGameOpen);
        assert_eq!(st.clips_save_hotkey, "Ctrl+G");
    }

    #[test]
    fn setup_state_preserves_existing_valid_devices_and_validates_hotkey() {
        let mut cfg = JimpeeConfig::default();
        cfg.channels.get_mut(&ChannelId::Master).unwrap().device_id = Some("speakers-1".into());
        cfg.clips.enabled = true;
        cfg.clips.save_hotkey = "NotAHotkey".into();
        let devs = sample_devices();
        let mut st = SetupUiState::from_config(&cfg, &devs, true, true);
        assert!(st.is_rerun);
        assert_eq!(st.selected_output_id.as_deref(), Some("speakers-1"));
        assert!(st.start_with_windows);
        assert!(!st.validate_clips_hotkey());
        assert!(!st.clips_hotkey_error.is_empty());

        st.clips_save_hotkey = "Alt+F10".into();
        assert!(st.validate_clips_hotkey());
        assert!(st.clips_hotkey_error.is_empty());
    }

    #[test]
    fn setup_view_layout_stays_within_centered_column_across_steps() {
        let ctx = egui::Context::default();
        apply_jimpee_theme(&ctx);
        let devs = sample_devices();
        let cfg = JimpeeConfig::default();
        let meters = MeterSnapshot::default();
        let driver_status = DriverStatus {
            virtual_drivers_detected: false,
            detected_driver_family: String::new(),
            mapped_endpoints: std::collections::HashMap::new(),
            missing_channels: Vec::new(),
            message: String::new(),
        };
        let apo_status = MicApoStatus::default();
        let studio_tools = StudioToolsStatus::default();
        let clips_runtime = ClipsRuntimeState::default();
        let view_ctx = SetupViewContext {
            devices: &devs,
            meters: &meters,
            driver_status: &driver_status,
            apo_status: &apo_status,
            studio_tools: &studio_tools,
            clips_runtime: &clips_runtime,
            clips_busy: false,
            clips_status: "",
            clips_error: "",
            driver_feedback: "",
            bg_busy: false,
        };

        for (step, clips_on) in [
            (SetupStep::Audio, false),
            (SetupStep::Clips, false),
            (SetupStep::Clips, true),
            (SetupStep::Preferences, true),
        ] {
            let mut st = SetupUiState::from_config(&cfg, &devs, false, false);
            st.step = step;
            st.clips_enabled = clips_on;

            for screen_w in [1920.0_f32, 1024.0, 620.0] {
                let raw = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(screen_w, 1080.0))),
                    ..Default::default()
                };
                // Run 2 frames so egui ScrollArea & layout sizing settle
                let mut last_output = None;
                for _ in 0..2 {
                    last_output = Some(ctx.run(raw.clone(), |ctx| {
                        let _ = render_setup_view(ctx, &mut st, &view_ctx);
                    }));
                }
                let output = last_output.unwrap();
                // Inspect painted shapes inside the CentralPanel (y between 74 and 1016):
                // no shape (other than the panel background fill itself) should extend past the centered 820px column.
                let expected_max_w = (screen_w - 48.0).min(820.0);
                let expected_left = (screen_w - expected_max_w) * 0.5;
                let expected_right = expected_left + expected_max_w + 16.0;
                let mut card_rects = Vec::new();
                let mut radio_widths = Vec::new();
                for clipped in &output.shapes {
                    let bb = clipped.shape.visual_bounding_rect();
                    if bb.is_positive()
                        && bb.top() >= 76.0
                        && bb.bottom() <= 1014.0
                        && bb.width() < screen_w - 10.0
                    {
                        assert!(
                            bb.right() <= expected_right,
                            "Overflow on step={step:?} clips_on={clips_on} screen_w={screen_w}: shape rect {bb:?} exceeds right bound {expected_right}"
                        );
                        if let egui::Shape::Rect(r) = &clipped.shape {
                            if r.fill == BG_CARD && r.rect.height() > 80.0 {
                                card_rects.push(r.rect);
                            }
                            if (r.rect.height() - 34.0).abs() < 1.0 && r.rect.width() > 20.0 {
                                radio_widths.push(r.rect.width());
                            }
                        }
                    }
                }
                if step == SetupStep::Audio && screen_w >= 1000.0 {
                    assert_eq!(
                        card_rects.len(),
                        3,
                        "Expected 3 cards (Headset, Mic, Cleanup) on Audio step at {screen_w}px, got {card_rects:?}"
                    );
                    let (headset, mic, cleanup) = (card_rects[0], card_rects[1], card_rects[2]);
                    // Headset and Mic sit side-by-side without overlapping
                    assert!(
                        mic.left() >= headset.right() + 10.0,
                        "Headset {headset:?} and Mic {mic:?} should be side-by-side"
                    );
                    assert!(
                        (headset.width() - mic.width()).abs() <= 2.0,
                        "Headset ({}) and Mic ({}) widths should match",
                        headset.width(),
                        mic.width()
                    );
                    assert!(
                        (headset.height() - mic.height()).abs() <= 4.0,
                        "Headset ({}) and Mic ({}) heights should match",
                        headset.height(),
                        mic.height()
                    );
                    // Cleanup card spans the same left..right column as the two cards above it
                    assert!(
                        (cleanup.left() - headset.left()).abs() <= 2.0
                            && (cleanup.right() - mic.right()).abs() <= 2.0,
                        "Cleanup {cleanup:?} should align with Headset {headset:?} .. Mic {mic:?}"
                    );
                    assert!(
                        radio_widths.len() >= 5,
                        "Expected device radio rows to render, got {radio_widths:?}"
                    );
                    for rw in &radio_widths {
                        assert!(
                            *rw > 300.0,
                            "Device radio row should not be squished (width={rw})"
                        );
                    }
                }
            }
        }
    }
}
