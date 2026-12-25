use crate::theme::*;
use crate::widgets::*;
use audio_windows::{
    LoadedStudioMedia, StudioEditParams, StudioPreviewState, StudioRecordState, StudioToolsStatus,
};
use egui::{
    pos2, vec2, Align, Align2, Color32, CornerRadius, FontId, Layout, Rect, RichText, Sense,
    Stroke, StrokeKind, Ui,
};

#[derive(Debug, Clone)]
pub enum StudioEvent {
    InstallTools,
    DownloadYouTube {
        url: String,
        cookies_browser: Option<String>,
    },
    PickCookiesFile,
    OpenChromeExtension,
    StartPcRecord,
    StopPcRecord,
    OpenLocalFile,
    PlayPreview,
    StopPreview,
    AddToSoundboard {
        clip_name: String,
    },
    ExportMp3 {
        clip_name: String,
    },
    GoToSoundboard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragTarget {
    None,
    StartHandle,
    EndHandle,
}

pub struct StudioUiState {
    pub url_input: String,
    pub cookies_browser: String,
    pub cookies_file_loaded: bool,
    pub clip_name: String,
    pub params: StudioEditParams,
    pub loaded: Option<LoadedStudioMedia>,
    pub busy: bool,
    pub progress: f32,
    pub status_msg: String,
    pub error_msg: String,
    pub last_exported_to_sb: bool,
    drag_target: DragTarget,
}

impl Default for StudioUiState {
    fn default() -> Self {
        Self {
            url_input: String::new(),
            cookies_browser: "none".into(),
            cookies_file_loaded: false,
            clip_name: String::new(),
            params: StudioEditParams::default(),
            loaded: None,
            busy: false,
            progress: 0.0,
            status_msg: String::new(),
            error_msg: String::new(),
            last_exported_to_sb: false,
            drag_target: DragTarget::None,
        }
    }
}

impl StudioUiState {
    pub fn set_loaded_media(&mut self, media: LoadedStudioMedia) {
        self.clip_name = media.title.clone();
        let dur = media.duration_sec.max(0.1);
        self.params.start_sec = 0.0;
        self.params.end_sec = dur;
        self.loaded = Some(media);
        self.error_msg.clear();
        self.last_exported_to_sb = false;
    }
}

fn format_time(sec: f32) -> String {
    let s = sec.max(0.0);
    let mins = (s / 60.0).floor() as u32;
    let rem = s - (mins as f32 * 60.0);
    format!("{mins:02}:{rem:05.2}")
}

pub fn render_studio_view(
    ui: &mut Ui,
    st: &mut StudioUiState,
    tools: &StudioToolsStatus,
    preview: &StudioPreviewState,
    record: &StudioRecordState,
) -> Vec<StudioEvent> {
    let mut events = Vec::new();

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 1. YouTube Download & Media Source Card
            apple_card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("YouTube Downloader & Media Import")
                            .strong()
                            .size(13.0)
                            .color(TEXT_PRIMARY),
                    );
                    help_tip(
                        ui,
                        "Paste any YouTube video or Shorts link to download audio automatically, trim the exact moment you want on the waveform, and send it straight to your Soundboard or export MP3.",
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if tools.ready() {
                            ui.label(
                                RichText::new("yt-dlp + FFmpeg Ready")
                                    .size(11.2)
                                    .color(ACCENT_GREEN),
                            );
                            status_dot(ui, ACCENT_GREEN, true);
                        } else {
                            if ui
                                .add_enabled(
                                    !st.busy,
                                    egui::Button::new(
                                        RichText::new("Install Tools (Portable)")
                                            .size(11.2)
                                            .color(Color32::WHITE),
                                    )
                                    .fill(ACCENT_BLUE)
                                    .corner_radius(CornerRadius::same(7)),
                                )
                                .on_hover_text(
                                    "Downloads portable yt-dlp.exe & ffmpeg.exe into %LOCALAPPDATA%\\JIMPEE\\tools (no admin required).",
                                )
                                .clicked()
                            {
                                events.push(StudioEvent::InstallTools);
                            }
                            ui.label(
                                RichText::new("Tools Not Installed")
                                    .size(11.2)
                                    .color(ACCENT_AMBER),
                            );
                            status_dot(ui, ACCENT_AMBER, true);
                        }
                    });
                });

                ui.add_space(10.0);

                // URL Input + Action Buttons + Instant Record PC Audio (zero cookies needed!)
                ui.horizontal_wrapped(|ui| {
                    let input_w = (ui.available_width() - 418.0).clamp(180.0, 520.0);
                    let url_resp = ui.add_enabled(
                        !st.busy && !record.is_recording,
                        egui::TextEdit::singleline(&mut st.url_input)
                            .hint_text("https://www.youtube.com/watch?v=... or Shorts link")
                            .desired_width(input_w),
                    );
                    let enter_pressed =
                        url_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                    let dl_btn = egui::Button::new(
                        RichText::new(if st.busy { "Working..." } else { "Download" })
                            .color(Color32::WHITE),
                    )
                    .fill(if st.busy || record.is_recording {
                        BG_WELL
                    } else {
                        ACCENT_BLUE
                    })
                    .corner_radius(CornerRadius::same(8))
                    .min_size(vec2(96.0, 28.0));

                    if ui
                        .add_enabled(
                            !st.busy && !record.is_recording && !st.url_input.trim().is_empty(),
                            dl_btn,
                        )
                        .clicked()
                        || (enter_pressed
                            && !st.busy
                            && !record.is_recording
                            && !st.url_input.trim().is_empty())
                    {
                        let cb = if st.cookies_browser == "none" {
                            None
                        } else {
                            Some(st.cookies_browser.clone())
                        };
                        events.push(StudioEvent::DownloadYouTube {
                            url: st.url_input.clone(),
                            cookies_browser: cb,
                        });
                    }

                    // Instant Record PC Audio button (captures Chrome / YouTube / TikTok / Twitch directly — zero cookies!)
                    let rec_label = if record.is_recording {
                        format!("Stop Rec ({:.1}s)", record.elapsed_sec)
                    } else {
                        "Record PC Audio".to_string()
                    };
                    let rec_btn = egui::Button::new(
                        RichText::new(rec_label)
                            .color(Color32::WHITE)
                            .strong(),
                    )
                    .fill(if record.is_recording {
                        DANGER_RED
                    } else {
                        Color32::from_rgb(180, 48, 52)
                    })
                    .corner_radius(CornerRadius::same(8))
                    .min_size(vec2(138.0, 28.0));
                    if ui
                        .add_enabled(!st.busy, rec_btn)
                        .on_hover_text(
                            "Records live audio playing in Chrome (YouTube, TikTok, Twitch, games) straight onto the waveform — ZERO cookies or login needed!",
                        )
                        .clicked()
                    {
                        if record.is_recording {
                            events.push(StudioEvent::StopPcRecord);
                        } else {
                            events.push(StudioEvent::StartPcRecord);
                        }
                    }

                    if ui
                        .add_enabled(
                            !st.busy && !record.is_recording,
                            egui::Button::new("Open File")
                                .corner_radius(CornerRadius::same(8))
                                .min_size(vec2(86.0, 28.0)),
                        )
                        .on_hover_text("Load any local .mp4, .mkv, .mp3, .wav, .ogg, or .flac file to trim & edit.")
                        .clicked()
                    {
                        events.push(StudioEvent::OpenLocalFile);
                    }
                });

                ui.add_space(8.0);

                // Optional YouTube Auth row (Google Chrome, Firefox, Edge, Brave, Opera, or cookies.txt)
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("YouTube Auth")
                            .size(11.5)
                            .color(TEXT_SECONDARY),
                    );
                    let cur_label = match st.cookies_browser.as_str() {
                        "chrome" => "Google Chrome",
                        "firefox" => "Firefox",
                        "edge" => "Microsoft Edge",
                        "file" => "cookies.txt (Loaded)",
                        "brave" => "Brave",
                        "opera" => "Opera",
                        _ => "None (Public)",
                    };
                    egui::ComboBox::from_id_salt("studio_browser_cookies")
                        .selected_text(RichText::new(cur_label).size(11.2))
                        .width(148.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut st.cookies_browser,
                                "none".to_string(),
                                "None (Public)",
                            );
                            ui.selectable_value(
                                &mut st.cookies_browser,
                                "chrome".to_string(),
                                "Google Chrome",
                            );
                            ui.selectable_value(
                                &mut st.cookies_browser,
                                "firefox".to_string(),
                                "Firefox",
                            );
                            ui.selectable_value(
                                &mut st.cookies_browser,
                                "edge".to_string(),
                                "Microsoft Edge",
                            );
                            ui.selectable_value(
                                &mut st.cookies_browser,
                                "brave".to_string(),
                                "Brave",
                            );
                            ui.selectable_value(
                                &mut st.cookies_browser,
                                "opera".to_string(),
                                "Opera",
                            );
                            if st.cookies_file_loaded {
                                ui.selectable_value(
                                    &mut st.cookies_browser,
                                    "file".to_string(),
                                    "cookies.txt (Loaded)",
                                );
                            }
                        });

                    if ui
                        .add_enabled(
                            !st.busy,
                            egui::Button::new(
                                RichText::new(if st.cookies_file_loaded {
                                    "Replace cookies.txt"
                                } else {
                                    "Load cookies.txt"
                                })
                                .size(11.0),
                            )
                            .corner_radius(CornerRadius::same(7)),
                        )
                        .on_hover_text(
                            "On Windows, Google Chrome locks its cookie database (DPAPI). Export cookies.txt once from Chrome and load it here — JIMPEE remembers it automatically.",
                        )
                        .clicked()
                    {
                        events.push(StudioEvent::PickCookiesFile);
                    }

                    if !st.cookies_file_loaded
                        && ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Chrome Export Extension")
                                        .size(10.8)
                                        .color(ACCENT_CYAN),
                                )
                                .corner_radius(CornerRadius::same(7)),
                            )
                            .on_hover_text(
                                "Opens 'Get cookies.txt LOCALLY' in Chrome Web Store so you can export your YouTube cookies.txt in 2 clicks.",
                            )
                            .clicked()
                    {
                        events.push(StudioEvent::OpenChromeExtension);
                    }

                    help_tip(
                        ui,
                        "Optional: if YouTube asks to sign in, choose your browser or load a cookies.txt file. Note: Google Chrome 127+ on Windows blocks direct cookie reading (DPAPI), so for Chrome use 'Chrome Export Extension' -> 'Load cookies.txt' once.",
                    );
                });

                // Live download/export progress bar or status
                if st.busy || !st.status_msg.is_empty() || !st.error_msg.is_empty() {
                    ui.add_space(8.0);
                    if st.busy {
                        let bar_w = ui.available_width();
                        let (bar_r, _) = ui.allocate_exact_size(vec2(bar_w, 6.0), Sense::hover());
                        ui.painter()
                            .rect_filled(bar_r, CornerRadius::same(3), BG_TRACK);
                        let fill = (bar_r.width() * st.progress.clamp(0.04, 1.0)).max(16.0);
                        ui.painter().rect_filled(
                            Rect::from_min_size(bar_r.min, vec2(fill, bar_r.height())),
                            CornerRadius::same(3),
                            ACCENT_BLUE,
                        );
                        ui.add_space(4.0);
                    }
                    if !st.error_msg.is_empty() {
                        ui.label(RichText::new(&st.error_msg).size(11.3).color(DANGER_RED));
                    } else if !st.status_msg.is_empty() {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(&st.status_msg)
                                    .size(11.3)
                                    .color(if st.last_exported_to_sb {
                                        ACCENT_GREEN
                                    } else {
                                        ACCENT_CYAN
                                    }),
                            );
                            if st.last_exported_to_sb
                                && ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("Open Soundboard ->")
                                                .size(11.0)
                                                .color(Color32::WHITE),
                                        )
                                        .fill(ACCENT_GREEN)
                                        .corner_radius(CornerRadius::same(6)),
                                    )
                                    .clicked()
                            {
                                events.push(StudioEvent::GoToSoundboard);
                            }
                        });
                    }
                }
            });

            ui.add_space(12.0);

            // 2. Interactive Waveform Trim Editor (or Clean Empty State)
            let st_busy = st.busy;
            if let Some(media) = st.loaded.as_ref() {
                let params = &mut st.params;
                let drag_target = &mut st.drag_target;
                let clip_name = &mut st.clip_name;
                let dur = media.duration_sec.max(0.1);
                params.start_sec = params.start_sec.clamp(0.0, (dur - 0.05).max(0.0));
                params.end_sec = params.end_sec.clamp(params.start_sec + 0.05, dur);
                let sel_dur = (params.end_sec - params.start_sec) / params.speed.clamp(0.5, 2.0);

                apple_card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());

                    // Header: Track Title + Selection Duration Badge
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(&media.title)
                                .strong()
                                .size(13.2)
                                .color(TEXT_PRIMARY),
                        );
                        if media.has_video {
                            value_pill(ui, "MP4 Video", 72.0);
                        } else {
                            value_pill(ui, "48 kHz Audio", 84.0);
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            value_pill(ui, &format!("Clip: {:.2}s", sel_dur), 82.0);
                            ui.label(
                                RichText::new(format!("Total {}", format_time(dur)))
                                    .size(11.2)
                                    .color(TEXT_MUTED),
                            );
                        });
                    });

                    ui.add_space(10.0);

                    // Interactive GPU-Painted Waveform Canvas with Draggable Start/End Trim Handles
                    let wave_w = ui.available_width();
                    let wave_h = 152.0;
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(wave_w, wave_h), Sense::click_and_drag());

                    let start_x = rect.min.x + (params.start_sec / dur) * rect.width();
                    let end_x = rect.min.x + (params.end_sec / dur) * rect.width();

                    // Handle dragging start/end trim brackets or clicking to adjust nearest edge
                    if resp.drag_started() {
                        if let Some(pos) = resp.interact_pointer_pos() {
                            let d_start = (pos.x - start_x).abs();
                            let d_end = (pos.x - end_x).abs();
                            if d_start <= 18.0 && d_start <= d_end {
                                *drag_target = DragTarget::StartHandle;
                            } else if d_end <= 18.0 {
                                *drag_target = DragTarget::EndHandle;
                            } else if d_start < d_end {
                                *drag_target = DragTarget::StartHandle;
                            } else {
                                *drag_target = DragTarget::EndHandle;
                            }
                        }
                    }
                    if resp.dragged() {
                        if let Some(pos) = resp.interact_pointer_pos() {
                            let t = ((pos.x - rect.min.x) / rect.width().max(1.0)).clamp(0.0, 1.0)
                                * dur;
                            match *drag_target {
                                DragTarget::StartHandle => {
                                    params.start_sec = t.min(params.end_sec - 0.05).max(0.0);
                                }
                                DragTarget::EndHandle => {
                                    params.end_sec = t.max(params.start_sec + 0.05).min(dur);
                                }
                                _ => {}
                            }
                        }
                    }
                    if resp.drag_stopped() {
                        *drag_target = DragTarget::None;
                    }
                    if resp.clicked() {
                        if let Some(pos) = resp.interact_pointer_pos() {
                            let t = ((pos.x - rect.min.x) / rect.width().max(1.0)).clamp(0.0, 1.0)
                                * dur;
                            if (t - params.start_sec).abs() < (t - params.end_sec).abs() {
                                params.start_sec = t.min(params.end_sec - 0.05).max(0.0);
                            } else {
                                params.end_sec = t.max(params.start_sec + 0.05).min(dur);
                            }
                        }
                    }

                    // Recompute handle coordinates after drag update
                    let start_x = rect.min.x + (params.start_sec / dur) * rect.width();
                    let end_x = rect.min.x + (params.end_sec / dur) * rect.width();

                    let p = ui.painter();
                    // Recessed dark waveform well
                    p.rect(
                        rect,
                        CornerRadius::same(10),
                        BG_WELL,
                        Stroke::new(1.0_f32, BORDER_HAIRLINE),
                        StrokeKind::Inside,
                    );

                    // Subtle center zero-line
                    let mid_y = rect.center().y;
                    p.line_segment(
                        [pos2(rect.min.x + 2.0, mid_y), pos2(rect.max.x - 2.0, mid_y)],
                        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 12)),
                    );

                    // Selected active region highlight
                    let sel_rect = Rect::from_min_max(
                        pos2(start_x, rect.min.y + 1.0),
                        pos2(end_x, rect.max.y - 1.0),
                    );
                    p.rect_filled(
                        sel_rect,
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(10, 132, 255, 24),
                    );

                    // Draw symmetric peak waveform bars
                    let bins = media.waveform_peaks.len().max(1);
                    let bar_step = rect.width() / bins as f32;
                    let half_h = (rect.height() * 0.43).max(8.0);
                    for (i, &pk) in media.waveform_peaks.iter().enumerate() {
                        let x = rect.min.x + (i as f32 + 0.5) * bar_step;
                        let h = (pk * half_h).max(1.5);
                        let inside = x >= start_x && x <= end_x;
                        let col = if inside {
                            ACCENT_CYAN
                        } else {
                            Color32::from_rgb(66, 72, 86)
                        };
                        p.line_segment(
                            [pos2(x, mid_y - h), pos2(x, mid_y + h)],
                            Stroke::new((bar_step * 0.72).clamp(1.0, 3.0), col),
                        );
                    }

                    // Dimmed curtains outside selection
                    if start_x > rect.min.x + 1.0 {
                        p.rect_filled(
                            Rect::from_min_max(rect.min, pos2(start_x, rect.max.y)),
                            CornerRadius::ZERO,
                            Color32::from_black_alpha(110),
                        );
                    }
                    if end_x < rect.max.x - 1.0 {
                        p.rect_filled(
                            Rect::from_min_max(pos2(end_x, rect.min.y), rect.max),
                            CornerRadius::ZERO,
                            Color32::from_black_alpha(110),
                        );
                    }

                    // Top & bottom selection bracket rails
                    p.line_segment(
                        [pos2(start_x, rect.min.y + 2.0), pos2(end_x, rect.min.y + 2.0)],
                        Stroke::new(2.0_f32, ACCENT_BLUE),
                    );
                    p.line_segment(
                        [pos2(start_x, rect.max.y - 2.0), pos2(end_x, rect.max.y - 2.0)],
                        Stroke::new(2.0_f32, ACCENT_BLUE),
                    );

                    // Draggable In (Start) & Out (End) handles
                    for (hx, col, tag) in [
                        (start_x, ACCENT_AMBER, "IN"),
                        (end_x, ACCENT_BLUE, "OUT"),
                    ] {
                        p.line_segment(
                            [pos2(hx, rect.min.y), pos2(hx, rect.max.y)],
                            Stroke::new(2.5_f32, col),
                        );
                        let pill =
                            Rect::from_center_size(pos2(hx, rect.min.y + 13.0), vec2(28.0, 16.0));
                        p.rect_filled(pill, CornerRadius::same(4), col);
                        p.text(
                            pill.center(),
                            Align2::CENTER_CENTER,
                            tag,
                            FontId::proportional(9.0),
                            Color32::BLACK,
                        );
                    }

                    // Live animated Playhead line when previewing
                    if preview.is_playing {
                        let px = rect.min.x
                            + (preview.playhead_sec.clamp(0.0, dur) / dur) * rect.width();
                        p.line_segment(
                            [pos2(px, rect.min.y + 2.0), pos2(px, rect.max.y - 2.0)],
                            Stroke::new(2.0_f32, Color32::WHITE),
                        );
                    }

                    ui.add_space(10.0);

                    // Transport & Fine Trim Controls Row
                    ui.horizontal_wrapped(|ui| {
                        let play_btn = egui::Button::new(
                            RichText::new(if preview.is_playing {
                                "Stop Preview"
                            } else {
                                "Play Selection"
                            })
                            .color(Color32::WHITE),
                        )
                        .fill(if preview.is_playing {
                            DANGER_RED
                        } else {
                            ACCENT_BLUE
                        })
                        .corner_radius(CornerRadius::same(8))
                        .min_size(vec2(112.0, 28.0));

                        if ui.add(play_btn).clicked() {
                            if preview.is_playing {
                                events.push(StudioEvent::StopPreview);
                            } else {
                                events.push(StudioEvent::PlayPreview);
                            }
                        }

                        ui.add_space(8.0);
                        apple_toggle(ui, &mut params.loop_preview, true);
                        ui.label(RichText::new("Loop").size(11.8).color(TEXT_SECONDARY));

                        ui.add_space(14.0);

                        // Fine-tune Start (IN)
                        ui.label(RichText::new("In").size(11.5).strong().color(ACCENT_AMBER));
                        if ui.small_button("-0.5s").clicked() {
                            params.start_sec = (params.start_sec - 0.5).max(0.0);
                        }
                        if ui.small_button("-0.1s").clicked() {
                            params.start_sec = (params.start_sec - 0.1).max(0.0);
                        }
                        value_pill(ui, &format_time(params.start_sec), 62.0);
                        if ui.small_button("+0.1s").clicked() {
                            params.start_sec = (params.start_sec + 0.1).min(params.end_sec - 0.05);
                        }
                        if ui.small_button("+0.5s").clicked() {
                            params.start_sec = (params.start_sec + 0.5).min(params.end_sec - 0.05);
                        }

                        ui.add_space(12.0);

                        // Fine-tune End (OUT)
                        ui.label(RichText::new("Out").size(11.5).strong().color(ACCENT_BLUE));
                        if ui.small_button("-0.5s").clicked() {
                            params.end_sec = (params.end_sec - 0.5).max(params.start_sec + 0.05);
                        }
                        if ui.small_button("-0.1s").clicked() {
                            params.end_sec = (params.end_sec - 0.1).max(params.start_sec + 0.05);
                        }
                        value_pill(ui, &format_time(params.end_sec), 62.0);
                        if ui.small_button("+0.1s").clicked() {
                            params.end_sec = (params.end_sec + 0.1).min(dur);
                        }
                        if ui.small_button("+0.5s").clicked() {
                            params.end_sec = (params.end_sec + 0.5).min(dur);
                        }

                        ui.add_space(8.0);
                        if ui.button("Full Track").clicked() {
                            params.start_sec = 0.0;
                            params.end_sec = dur;
                        }
                    });
                });

                ui.add_space(12.0);

                // 3. Bottom 2-Column Responsive Polish + Export Cards
                ui.columns(2, |cols| {
                    // Left: Audio Polish Controls
                    cols[0].vertical(|ui| {
                        apple_card_frame().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Audio Polish")
                                        .strong()
                                        .size(13.0)
                                        .color(TEXT_PRIMARY),
                                );
                                help_tip(
                                    ui,
                                    "Applied live to Preview, Soundboard export, MP3, and MP4 exports so every clip sounds clean and leveled.",
                                );
                            });
                            ui.add_space(8.0);

                            let sw = (ui.available_width() - 165.0).clamp(80.0, 260.0);

                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Auto-Normalize (-1 dB)")
                                        .size(11.8)
                                        .color(TEXT_SECONDARY),
                                );
                                help_tip(
                                    ui,
                                    "Automatically boosts quiet clips to consistent studio loudness (-1 dBFS peak) without clipping.",
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    apple_toggle(ui, &mut params.normalize, true);
                                });
                            });
                            ui.add_space(6.0);

                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    [72.0, 18.0],
                                    egui::Label::new(
                                        RichText::new("Gain").size(11.5).color(TEXT_SECONDARY),
                                    ),
                                );
                                apple_slider(
                                    ui,
                                    &mut params.gain_db,
                                    -12.0..=12.0,
                                    ACCENT_BLUE,
                                    true,
                                    sw,
                                );
                                value_pill(ui, &format!("{:+.1} dB", params.gain_db), 58.0);
                            });
                            ui.add_space(4.0);

                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    [72.0, 18.0],
                                    egui::Label::new(
                                        RichText::new("Fade In").size(11.5).color(TEXT_SECONDARY),
                                    ),
                                );
                                apple_slider(
                                    ui,
                                    &mut params.fade_in_ms,
                                    0.0..=1000.0,
                                    ACCENT_CYAN,
                                    true,
                                    sw,
                                );
                                value_pill(
                                    ui,
                                    &format!("{} ms", params.fade_in_ms.round() as i32),
                                    58.0,
                                );
                            });
                            ui.add_space(4.0);

                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    [72.0, 18.0],
                                    egui::Label::new(
                                        RichText::new("Fade Out").size(11.5).color(TEXT_SECONDARY),
                                    ),
                                );
                                apple_slider(
                                    ui,
                                    &mut params.fade_out_ms,
                                    0.0..=1000.0,
                                    ACCENT_CYAN,
                                    true,
                                    sw,
                                );
                                value_pill(
                                    ui,
                                    &format!("{} ms", params.fade_out_ms.round() as i32),
                                    58.0,
                                );
                            });
                            ui.add_space(4.0);

                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    [72.0, 18.0],
                                    egui::Label::new(
                                        RichText::new("Speed").size(11.5).color(TEXT_SECONDARY),
                                    ),
                                );
                                apple_slider(
                                    ui,
                                    &mut params.speed,
                                    0.5..=2.0,
                                    ACCENT_PURPLE,
                                    true,
                                    (sw - 38.0).max(60.0),
                                );
                                value_pill(ui, &format!("{:.2}x", params.speed), 48.0);
                                if ui.small_button("1x").clicked() {
                                    params.speed = 1.0;
                                }
                            });
                        });
                    });

                    // Right: Name & One-Click Export
                    cols[1].vertical(|ui| {
                        apple_card_frame().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new("Export Clip")
                                    .strong()
                                    .size(13.0)
                                    .color(TEXT_PRIMARY),
                            );
                            ui.add_space(8.0);

                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Clip Name").size(11.5).color(TEXT_SECONDARY),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(clip_name)
                                        .desired_width((ui.available_width() - 8.0).max(140.0)),
                                );
                            });

                            ui.add_space(12.0);

                            // Primary CTA: Send straight to JIMPEE Soundboard!
                            let sb_btn = egui::Button::new(
                                RichText::new("+ Send Directly to Soundboard")
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(ACCENT_GREEN)
                            .corner_radius(CornerRadius::same(9))
                            .min_size(vec2(ui.available_width(), 36.0));
                            if ui.add_enabled(!st_busy, sb_btn).clicked() {
                                events.push(StudioEvent::AddToSoundboard {
                                    clip_name: clip_name.clone(),
                                });
                            }

                            ui.add_space(8.0);

                            if ui
                                .add_enabled(
                                    !st_busy,
                                    egui::Button::new("Export Audio (.mp3)")
                                        .corner_radius(CornerRadius::same(8))
                                        .min_size(vec2(ui.available_width(), 30.0)),
                                )
                                .on_hover_text(
                                    "Saves polished 192 kbps MP3 into Music\\JIMPEE Clips\\",
                                )
                                .clicked()
                            {
                                events.push(StudioEvent::ExportMp3 {
                                    clip_name: clip_name.clone(),
                                });
                            }

                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(
                                    "Soundboard clips are saved locally and immediately ready to trigger on Discord.",
                                )
                                .size(10.8)
                                .color(TEXT_MUTED),
                            );
                        });
                    });
                });
            } else {
                // Clean Empty State Card
                let avail = ui.available_size();
                egui::Frame::new()
                    .fill(BG_PANEL)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(egui::Margin::same(32))
                    .show(ui, |ui| {
                        ui.set_min_size(vec2(
                            (avail.x - 66.0).max(200.0),
                            (avail.y - 82.0).max(200.0),
                        ));
                        ui.vertical_centered(|ui| {
                            ui.add_space(40.0);
                            ui.label(
                                RichText::new("JIMPEE Clip Studio")
                                    .size(16.5)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(
                                    "1. Paste any YouTube link above (or open a local video / audio file)",
                                )
                                .size(12.2)
                                .color(TEXT_SECONDARY),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "2. Drag the IN & OUT handles on the waveform and preview your cut live",
                                )
                                .size(12.2)
                                .color(TEXT_SECONDARY),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "3. Send straight to your Soundboard (Post-AI-NC) or export as MP3",
                                )
                                .size(12.2)
                                .color(TEXT_SECONDARY),
                            );
                        });
                    });
            }
        });

    events
}
