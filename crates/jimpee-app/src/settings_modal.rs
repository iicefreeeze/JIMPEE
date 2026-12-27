use crate::theme::*;
use crate::widgets::*;
use audio_core::{
    AudioDeviceInfo, ChannelId, DeviceFlow, DriverStatus, JimpeeConfig, MicApoStatus,
};
use audio_windows::{
    resolve_virtual_endpoints, UpdateInfo, CABLE_CHANNELS, CURRENT_VERSION, GITHUB_REPO,
};
use egui::{vec2, Align, Color32, CornerRadius, Layout, Rect, RichText, Sense, Stroke};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateUiStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available,
    NoReleasesYet,
    Applying,
    Error,
}

#[derive(Debug, Clone)]
pub struct UpdaterUiState {
    pub status: UpdateUiStatus,
    pub checking: bool,
    pub applying: bool,
    pub progress: f32,
    pub status_text: String,
    pub error_text: String,
    pub available: Option<UpdateInfo>,
    pub start_with_windows: bool,
    pub hotkeys_dirty: bool,
}

impl Default for UpdaterUiState {
    fn default() -> Self {
        Self {
            status: UpdateUiStatus::Idle,
            checking: false,
            applying: false,
            progress: 0.0,
            status_text: format!("v{CURRENT_VERSION} — Ready to check GitHub Releases"),
            error_text: String::new(),
            available: None,
            start_with_windows: false,
            hotkeys_dirty: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsAction {
    ConfigChanged { restart_engine: bool },
    HotkeysChanged,
    InstallDrivers,
    InstallMicApo,
    UninstallMicApo,
    RefreshDevices,
    CheckForUpdates,
    InstallUpdate,
    OpenReleasesPage,
    ToggleStartWithWindows(bool),
    OpenSetupWizard,
}

/// One virtual cable and the channel it serves. Returns true when the user changes it.
fn cable_channel_row(
    ui: &mut egui::Ui,
    config: &mut JimpeeConfig,
    in_use: &HashMap<ChannelId, AudioDeviceInfo>,
    cable: &AudioDeviceInfo,
) -> bool {
    let current = CABLE_CHANNELS
        .into_iter()
        .find(|ch| in_use.get(ch).is_some_and(|d| d.id == cable.id));
    let chosen = CABLE_CHANNELS.into_iter().find(|ch| {
        config
            .channels
            .get(ch)
            .is_some_and(|c| c.virtual_endpoint_id.as_deref() == Some(cable.id.as_str()))
    });
    let label = |ch: ChannelId| match ch {
        ChannelId::Mic => "Mic (for Discord / OBS)",
        _ => channel_title(ch),
    };

    let streaming = config.streamer_mode.enabled
        && config.streamer_mode.stream_device_id.as_deref() == Some(cable.id.as_str());

    let mut picked: Option<Option<ChannelId>> = None;
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(truncate_end(&cable.name, 38))
                .size(11.0)
                .color(TEXT_SECONDARY),
        )
        .on_hover_text(&cable.name);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (text, color) = match current {
                Some(ch) => (label(ch), channel_color(ch)),
                None if streaming => ("Stream Mix output", ACCENT_BLUE),
                None => ("Not used", TEXT_MUTED),
            };
            egui::ComboBox::from_id_salt(("cable_channel", &cable.id))
                .selected_text(RichText::new(text).size(11.0).color(color))
                .width(170.0)
                .show_ui(ui, |ui| {
                    if ui.selectable_label(chosen.is_none(), "Automatic").clicked() {
                        picked = Some(None);
                    }
                    for ch in CABLE_CHANNELS {
                        if ui.selectable_label(chosen == Some(ch), label(ch)).clicked() {
                            picked = Some(Some(ch));
                        }
                    }
                });
        });
    });
    match picked {
        Some(channel) if channel != chosen => {
            config.bind_virtual_endpoint(&cable.id, channel);
            true
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_settings_modal(
    ctx: &egui::Context,
    open: &mut bool,
    config: &mut JimpeeConfig,
    devices: &[AudioDeviceInfo],
    driver_status: &DriverStatus,
    apo_status: &MicApoStatus,
    driver_feedback: &str,
    updater: &mut UpdaterUiState,
) -> Vec<SettingsAction> {
    let mut actions = Vec::new();
    if !*open {
        return actions;
    }

    if modal_escape_pressed(ctx) {
        *open = false;
        return actions;
    }

    let backdrop_clicked = draw_modal_backdrop(ctx, "settings_modal_backdrop");

    let render_devs: Vec<&AudioDeviceInfo> = devices
        .iter()
        .filter(|d| d.flow == DeviceFlow::Render)
        .collect();

    let screen = ctx.screen_rect();
    let win_w = (screen.width() - 48.0).clamp(380.0, 560.0);
    let win_h = (screen.height() - 64.0).clamp(360.0, 540.0);

    let win_resp = egui::Window::new("Settings")
        .open(open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .fixed_size([win_w, win_h])
        .frame(
            egui::Frame::window(&ctx.style())
                .fill(BG_PANEL)
                .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                .corner_radius(CornerRadius::same(14))
                .inner_margin(egui::Margin::same(16)),
        )
        .show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                // 0. Automatic Software Updates (GitHub Releases)
                apple_card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("Software Updates  ·  v{CURRENT_VERSION}"))
                                .strong()
                                .size(13.0)
                                .color(TEXT_PRIMARY),
                        );
                        help_tip(
                            ui,
                            "JIMPEE checks github.com/iicefreeeze/JIMPEE Releases automatically on startup. Updates verify SHA-256 checksums, replace binaries cleanly, and preserve all your settings & Soundboard clips.",
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let (badge_txt, badge_col) = match updater.status {
                                UpdateUiStatus::Applying => ("Updating...", ACCENT_BLUE),
                                UpdateUiStatus::Checking => ("Checking...", ACCENT_CYAN),
                                UpdateUiStatus::Available => ("Update Available", ACCENT_BLUE),
                                UpdateUiStatus::UpToDate => ("Up to Date", ACCENT_GREEN),
                                UpdateUiStatus::Error => ("Check Failed", ACCENT_AMBER),
                                UpdateUiStatus::NoReleasesYet => ("No Releases", TEXT_MUTED),
                                UpdateUiStatus::Idle => ("Ready", TEXT_SECONDARY),
                            };
                            ui.label(RichText::new(badge_txt).size(11.0).color(badge_col));
                            status_dot(ui, badge_col, true);
                        });
                    });

                    ui.label(
                        RichText::new(format!("Source: github.com/{GITHUB_REPO}"))
                            .size(10.8)
                            .color(TEXT_MUTED),
                    );
                    if !updater.error_text.is_empty() {
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new(&updater.error_text)
                                .size(11.0)
                                .color(DANGER_RED),
                        );
                    } else if !updater.status_text.is_empty() {
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new(&updater.status_text)
                                .size(11.2)
                                .color(if updater.available.is_some() {
                                    ACCENT_CYAN
                                } else {
                                    TEXT_SECONDARY
                                }),
                        );
                    }

                    if updater.applying {
                        ui.add_space(5.0);
                        let bar_w = ui.available_width();
                        let (bar_r, _) = ui.allocate_exact_size(vec2(bar_w, 6.0), Sense::hover());
                        ui.painter()
                            .rect_filled(bar_r, CornerRadius::same(3), BG_TRACK);
                        let fill = (bar_r.width() * updater.progress.clamp(0.05, 1.0)).max(14.0);
                        ui.painter().rect_filled(
                            Rect::from_min_size(bar_r.min, vec2(fill, bar_r.height())),
                            CornerRadius::same(3),
                            ACCENT_BLUE,
                        );
                    }

                    if let Some(info) = &updater.available {
                        if !info.notes.is_empty() {
                            ui.add_space(5.0);
                            egui::Frame::new()
                                .fill(BG_WELL)
                                .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(egui::Margin::same(8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    let preview_notes: String =
                                        info.notes.chars().take(280).collect();
                                    ui.label(
                                        RichText::new(preview_notes)
                                            .size(10.8)
                                            .color(TEXT_SECONDARY),
                                    );
                                });
                        }
                    }

                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        let busy = updater.checking || updater.applying;
                        if let Some(info) = &updater.available {
                            if info.is_newer {
                                let btn = egui::Button::new(
                                    RichText::new(format!(
                                        "Download & Install v{}",
                                        info.latest_version
                                    ))
                                    .color(Color32::WHITE),
                                )
                                .fill(ACCENT_BLUE)
                                .corner_radius(CornerRadius::same(7));
                                if ui.add_enabled(!busy, btn).clicked() {
                                    actions.push(SettingsAction::InstallUpdate);
                                }
                            }
                        }
                        if ui
                            .add_enabled(!busy, egui::Button::new("Check for Updates"))
                            .clicked()
                        {
                            actions.push(SettingsAction::CheckForUpdates);
                        }
                        if ui.button("Open GitHub Releases").clicked() {
                            actions.push(SettingsAction::OpenReleasesPage);
                        }
                    });
                });

                ui.add_space(10.0);

                // 1. Virtual Audio Drivers
                apple_card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Audio Routing & Drivers")
                                .strong()
                                .size(13.0)
                                .color(TEXT_PRIMARY),
                        );
                        help_tip(
                            ui,
                            "EQ & effects on Game, Chat, Media and Aux need a virtual cable. Each cable serves one channel: choose which one here. Apps you put on that channel are moved to the cable automatically.",
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let ok = driver_status.virtual_drivers_detected || apo_status.installed;
                            let col = if ok { ACCENT_GREEN } else { ACCENT_AMBER };
                            ui.label(
                                RichText::new(if ok { "Ready" } else { "Setup Needed" })
                                    .size(11.0)
                                    .color(col),
                            );
                            status_dot(ui, col, true);
                        });
                    });
                    ui.label(
                        RichText::new(&driver_status.message)
                            .size(11.2)
                            .color(TEXT_SECONDARY),
                    );

                    let cables: Vec<&AudioDeviceInfo> = render_devs
                        .iter()
                        .copied()
                        .filter(|d| d.is_virtual)
                        .collect();
                    if !cables.is_empty() {
                        ui.add_space(4.0);
                        egui::Frame::new()
                            .fill(BG_WELL)
                            .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                let in_use =
                                    resolve_virtual_endpoints(config, devices, apo_status.installed);
                                for cable in cables {
                                    if cable_channel_row(ui, config, &in_use, cable) {
                                        actions.push(SettingsAction::ConfigChanged {
                                            restart_engine: true,
                                        });
                                    }
                                }
                            });
                    }

                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        if apo_status.installed {
                            if ui.button("Uninstall Direct Mic APO").clicked() {
                                actions.push(SettingsAction::UninstallMicApo);
                            }
                        } else if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Enable Direct Mic APO (No Cable)")
                                        .color(Color32::WHITE),
                                )
                                .fill(ACCENT_BLUE),
                            )
                            .clicked()
                        {
                            actions.push(SettingsAction::InstallMicApo);
                        }
                        if !driver_status.virtual_drivers_detected
                            && ui.button("Install Virtual Cable").clicked()
                        {
                            actions.push(SettingsAction::InstallDrivers);
                        }
                        if ui.button("Refresh Devices").clicked() {
                            actions.push(SettingsAction::RefreshDevices);
                        }
                    });

                    if apo_status.installed {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Re-attach at every startup")
                                    .size(12.0)
                                    .color(TEXT_PRIMARY),
                            );
                            help_tip(
                                ui,
                                "At every Windows boot, JIMPEE automatically re-attaches the Direct Mic APO to your current microphone in the background (no console window). Windows shows one UAC prompt: just accept it.",
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if apple_toggle(ui, &mut config.auto_reattach_mic_apo, true)
                                    .changed()
                                {
                                    actions.push(SettingsAction::ConfigChanged {
                                        restart_engine: false,
                                    });
                                }
                            });
                        });
                    }

                    if !driver_feedback.is_empty() {
                        ui.add_space(4.0);
                        ui.label(RichText::new(driver_feedback).size(11.0).color(ACCENT_CYAN));
                    }
                });

                ui.add_space(10.0);

                // 2. Streamer Mode
                apple_card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Streamer Mode")
                                .strong()
                                .size(13.0)
                                .color(TEXT_PRIMARY),
                        );
                        help_tip(
                            ui,
                            "Splits every channel strip into two independent volume faders: Personal Mix (your headphones) and Stream Mix (sent to OBS or Discord).",
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if apple_toggle(ui, &mut config.streamer_mode.enabled, true).changed() {
                                actions.push(SettingsAction::ConfigChanged {
                                    restart_engine: true,
                                });
                            }
                        });
                    });
                    ui.label(
                        RichText::new("Dual faders for Personal Mix (headset) and Stream Mix (OBS).")
                            .size(11.0)
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Stream Output")
                                .size(11.5)
                                .color(TEXT_SECONDARY),
                        );
                        let current_name = config
                            .streamer_mode
                            .stream_device_id
                            .as_deref()
                            .and_then(|id| render_devs.iter().find(|d| d.id == id))
                            .map(|d| d.name.as_str())
                            .unwrap_or("None");

                        egui::ComboBox::from_id_salt("stream_out_dev_combo")
                            .selected_text(current_name)
                            .width((ui.available_width() - 16.0).max(160.0))
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(
                                        config.streamer_mode.stream_device_id.is_none(),
                                        "None",
                                    )
                                    .clicked()
                                {
                                    config.streamer_mode.stream_device_id = None;
                                    actions.push(SettingsAction::ConfigChanged {
                                        restart_engine: true,
                                    });
                                }
                                for d in &render_devs {
                                    let label = if d.is_virtual {
                                        format!("{} (Virtual)", d.name)
                                    } else {
                                        d.name.clone()
                                    };
                                    if ui
                                        .selectable_label(
                                            config.streamer_mode.stream_device_id.as_deref()
                                                == Some(d.id.as_str()),
                                            label,
                                        )
                                        .clicked()
                                    {
                                        config.streamer_mode.stream_device_id = Some(d.id.clone());
                                        actions.push(SettingsAction::ConfigChanged {
                                            restart_engine: true,
                                        });
                                    }
                                }
                            });
                    });
                });

                ui.add_space(10.0);

                // 3. Global Shortcuts
                apple_card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Global Shortcuts")
                                .strong()
                                .size(13.0)
                                .color(TEXT_PRIMARY),
                        );
                        help_tip(
                            ui,
                            "System-wide keyboard shortcuts that work even while in-game or minimized to the System Tray.",
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if apple_toggle(ui, &mut config.hotkeys.enabled, true).changed() {
                                actions.push(SettingsAction::HotkeysChanged);
                            }
                        });
                    });
                    ui.add_space(6.0);
                    let mut enter_apply = false;
                    egui::Grid::new("hotkeys_grid")
                        .num_columns(2)
                        .spacing([14.0, 6.0])
                        .show(ui, |ui| {
                            let rows: [(&str, &mut String); 8] = [
                                ("ChatMix -> Game", &mut config.hotkeys.chatmix_game),
                                ("ChatMix -> Chat", &mut config.hotkeys.chatmix_chat),
                                ("Toggle Mic Mute", &mut config.hotkeys.mic_mute),
                                ("Toggle Master Mute", &mut config.hotkeys.master_mute),
                                ("Toggle Streamer Mode", &mut config.hotkeys.streamer_mode),
                                ("Stop Soundboard", &mut config.soundboard.stop_hotkey),
                                ("Save Instant Replay Clip", &mut config.clips.save_hotkey),
                                ("Drop Clip Bookmark", &mut config.clips.bookmark_hotkey),
                            ];
                            for (label, field) in rows {
                                ui.label(RichText::new(label).size(11.5).color(TEXT_SECONDARY));
                                let resp = ui.add(
                                    egui::TextEdit::singleline(field).desired_width(170.0),
                                );
                                if resp.changed() {
                                    updater.hotkeys_dirty = true;
                                }
                                if resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    enter_apply = true;
                                }
                                ui.end_row();
                            }
                        });

                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let apply_btn = if updater.hotkeys_dirty {
                            egui::Button::new(
                                RichText::new("Apply Shortcuts").color(Color32::WHITE),
                            )
                            .fill(ACCENT_BLUE)
                        } else {
                            egui::Button::new("Apply Shortcuts")
                        };
                        if ui.add(apply_btn).clicked() || enter_apply {
                            updater.hotkeys_dirty = false;
                            actions.push(SettingsAction::HotkeysChanged);
                        }
                        if updater.hotkeys_dirty {
                            ui.label(
                                RichText::new("Unsaved shortcut changes")
                                    .size(10.8)
                                    .color(ACCENT_AMBER),
                            );
                        }
                    });
                });

                ui.add_space(10.0);

                // 4. Background System Tray & Startup
                apple_card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Keep Running in System Tray")
                                .strong()
                                .size(13.0)
                                .color(TEXT_PRIMARY),
                        );
                        help_tip(
                            ui,
                            "When enabled, clicking the window close button hides JIMPEE to the Windows System Tray and stops GPU rendering while keeping audio processing active.",
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if apple_toggle(ui, &mut config.minimize_to_tray, true).changed() {
                                actions.push(SettingsAction::ConfigChanged {
                                    restart_engine: false,
                                });
                            }
                        });
                    });
                    ui.label(
                        RichText::new(
                            "Closing the window hides it to the System Tray and pauses GPU rendering while keeping audio & shortcuts running.",
                        )
                        .size(11.0)
                        .color(TEXT_MUTED),
                    );

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Start with Windows")
                                .strong()
                                .size(13.0)
                                .color(TEXT_PRIMARY),
                        );
                        help_tip(
                            ui,
                            "Launches JIMPEE automatically when you sign into Windows (per-user startup entry, no admin rights required).",
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if apple_toggle(ui, &mut updater.start_with_windows, true).changed() {
                                actions.push(SettingsAction::ToggleStartWithWindows(
                                    updater.start_with_windows,
                                ));
                            }
                        });
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(
                                RichText::new("Setup Wizard")
                                    .strong()
                                    .size(13.0)
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                RichText::new(
                                    "Re-run the initial setup to pick your headset, mic, and Clips.",
                                )
                                .size(11.0)
                                .color(TEXT_MUTED),
                            );
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("Run Setup Wizard").clicked() {
                                actions.push(SettingsAction::OpenSetupWizard);
                            }
                        });
                    });
                });
            });
        });

    if let Some(ir) = win_resp {
        ctx.move_to_top(ir.response.layer_id);
    }
    if backdrop_clicked && !ctx.memory(|m| m.any_popup_open()) {
        *open = false;
    }

    actions
}
