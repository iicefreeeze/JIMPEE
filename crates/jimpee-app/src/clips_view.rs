use crate::theme::*;
use crate::widgets::*;
use audio_core::ClipsConfig;
use audio_windows::{
    ClipEditorMedia, ClipsRuntimeState, DiscordTier, RgbFrame, SavedClipInfo, StudioToolsStatus,
};
use egui::{
    pos2, vec2, Align, Align2, Color32, ColorImage, CornerRadius, FontId, Layout, Rect, RichText,
    Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui,
};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::sync::mpsc;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub enum ClipsEvent {
    ToggleReplay,
    ConfigChanged {
        restart_recorder: bool,
    },
    RedetectGpu,
    HotkeyChanged,
    SaveReplayNow,
    RefreshGallery,
    OpenClipsFolder,
    InstallTools,
    OpenClipEditor(String),
    CloseClipEditor,
    EditorPlayToggle,
    EditorSeek(f32),
    EditorExportDiscord {
        path: String,
        start_sec: f32,
        end_sec: f32,
        tier: DiscordTier,
    },
    PlayClipExternal(String),
    EditAudioInSoundboardStudio(String),
    RevealClip(String),
    DeleteClip(String),
    DragDropClipToDiscord(String),
    CopyClipFileToClipboard(String),
    CloseDropPopup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimelineDrag {
    None,
    InHandle,
    OutHandle,
    Playhead,
}

pub struct ClipEditorState {
    pub media: ClipEditorMedia,
    pub start_sec: f32,
    pub end_sec: f32,
    pub playhead_sec: f32,
    pub is_playing: bool,
    pub show_share_modal: bool,
    pub selected_tier: DiscordTier,
    pub preview_tex: Option<TextureHandle>,
    pub filmstrip_tex: Vec<TextureHandle>,
    drag: TimelineDrag,
    last_seek_sent: f32,
}

impl ClipEditorState {
    pub fn from_media(ctx: &egui::Context, media: ClipEditorMedia) -> Self {
        let dur = media.duration_sec.max(0.2);
        let preview_tex = media.initial_preview.as_ref().map(|f| {
            ctx.load_texture(
                "clip_editor_preview",
                rgb_to_color_image(f),
                TextureOptions::LINEAR,
            )
        });
        let filmstrip_tex = media
            .filmstrip
            .iter()
            .enumerate()
            .map(|(i, f)| {
                ctx.load_texture(
                    format!("clip_filmstrip_{i}"),
                    rgb_to_color_image(f),
                    TextureOptions::LINEAR,
                )
            })
            .collect();

        Self {
            media,
            start_sec: 0.0,
            end_sec: dur,
            playhead_sec: 0.0,
            is_playing: false,
            show_share_modal: false,
            selected_tier: DiscordTier::Free10Mb,
            preview_tex,
            filmstrip_tex,
            drag: TimelineDrag::None,
            last_seek_sent: -1.0,
        }
    }

    pub fn update_preview_frame(&mut self, ctx: &egui::Context, frame: &RgbFrame) {
        let img = rgb_to_color_image(frame);
        if let Some(tex) = &mut self.preview_tex {
            tex.set(img, TextureOptions::LINEAR);
        } else {
            self.preview_tex =
                Some(ctx.load_texture("clip_editor_preview", img, TextureOptions::LINEAR));
        }
    }
}

#[derive(Clone)]
pub struct DiscordDropPopupState {
    pub clip: SavedClipInfo,
    pub tier: DiscordTier,
    pub feedback: String,
}

type ThumbResult = (String, Result<ColorImage, String>);

#[derive(Default)]
pub struct ThumbCache {
    thumbs: HashMap<String, TextureHandle>,
    pending: HashSet<String>,
    failed: HashSet<String>,
    tx: Option<mpsc::Sender<(String, egui::Context)>>,
    rx_queue: Arc<Mutex<Vec<ThumbResult>>>,
}

impl ThumbCache {
    pub fn poll_loaded(&mut self, ctx: &egui::Context) {
        let ready: Vec<ThumbResult> = {
            let mut q = self.rx_queue.lock();
            if q.is_empty() {
                return;
            }
            std::mem::take(&mut *q)
        };
        for (path, res) in ready {
            self.pending.remove(&path);
            match res {
                Ok(img) => {
                    let tex =
                        ctx.load_texture(format!("clip_thumb_{path}"), img, TextureOptions::LINEAR);
                    self.thumbs.insert(path, tex);
                }
                Err(_) => {
                    self.failed.insert(path);
                }
            }
        }
    }

    pub fn ensure_thumb(&mut self, ctx: &egui::Context, path: &str) -> Option<egui::TextureId> {
        if let Some(tex) = self.thumbs.get(path) {
            return Some(tex.id());
        }
        if self.failed.contains(path) || self.pending.contains(path) {
            return None;
        }
        if self.tx.is_none() {
            let (tx, rx) = mpsc::channel::<(String, egui::Context)>();
            let out_q = self.rx_queue.clone();
            let _ = std::thread::Builder::new()
                .name("jimpee-thumb-decoder".into())
                .spawn(move || {
                    while let Ok((p, c)) = rx.recv() {
                        let decoded = load_png_color_image(&p);
                        out_q.lock().push((p, decoded));
                        c.request_repaint();
                    }
                });
            self.tx = Some(tx);
        }
        if let Some(tx) = &self.tx {
            self.pending.insert(path.to_string());
            let _ = tx.send((path.to_string(), ctx.clone()));
        }
        None
    }

    pub fn prune(&mut self, keep_paths: &HashSet<&str>) {
        self.thumbs.retain(|k, _| keep_paths.contains(k.as_str()));
    }

    pub fn clear_failed(&mut self) {
        self.failed.clear();
    }
}

#[derive(Default)]
pub struct ClipsUiState {
    pub clips: Vec<SavedClipInfo>,
    pub editor: Option<ClipEditorState>,
    pub drop_popup: Option<DiscordDropPopupState>,
    pub busy: bool,
    pub status_msg: String,
    pub error_msg: String,
    pub confirm_delete_path: Option<String>,
    pub thumb_cache: ThumbCache,
}

impl ClipsUiState {
    pub fn poll_loaded_thumbs(&mut self, ctx: &egui::Context) {
        self.thumb_cache.poll_loaded(ctx);
    }

    pub fn prune_thumbs(&mut self) {
        let mut keep: HashSet<&str> = self
            .clips
            .iter()
            .filter_map(|c| c.thumb_path.as_deref())
            .collect();
        if let Some(tp) = self
            .drop_popup
            .as_ref()
            .and_then(|p| p.clip.thumb_path.as_deref())
        {
            keep.insert(tp);
        }
        self.thumb_cache.prune(&keep);
    }

    pub fn clear_failed_thumbs(&mut self) {
        self.thumb_cache.clear_failed();
    }
}

fn rgb_to_color_image(f: &RgbFrame) -> ColorImage {
    ColorImage::from_rgb([f.width as usize, f.height as usize], &f.rgb)
}

fn load_png_color_image(path: &str) -> Result<ColorImage, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut decoder = png::Decoder::new(file);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    let bytes = &buf[..info.buffer_size()];
    let size = [info.width as usize, info.height as usize];
    match info.color_type {
        png::ColorType::Rgba => Ok(ColorImage::from_rgba_unmultiplied(size, bytes)),
        png::ColorType::Rgb => Ok(ColorImage::from_rgb(size, bytes)),
        _ => Err("Unsupported thumbnail pixel format".into()),
    }
}

fn format_duration(sec: f32) -> String {
    let s = sec.max(0.0).round() as u32;
    format!("{:02}:{:02}", s / 60, s % 60)
}

fn format_timecode(sec: f32) -> String {
    let s = sec.max(0.0);
    let m = (s / 60.0).floor() as u32;
    let rem = s - (m as f32 * 60.0);
    format!("{m:02}:{rem:04.1}")
}

fn format_size(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1.0 {
        format!("{mb:.2} MB")
    } else {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    }
}

pub fn render_clips_view(
    ui: &mut Ui,
    st: &mut ClipsUiState,
    cfg: &mut ClipsConfig,
    rt: &ClipsRuntimeState,
    tools: &StudioToolsStatus,
    modals_open: bool,
) -> Vec<ClipsEvent> {
    st.poll_loaded_thumbs(ui.ctx());
    if st.editor.is_some() {
        return render_clip_editor_view(ui, st, modals_open);
    }
    render_clips_gallery_view(ui, st, cfg, rt, tools)
}

// ============================================================================
// 1. Dedicated Clip Video Editor View (Video Stage + Filmstrip Trim Timeline + Share to Discord)
// ============================================================================

fn render_clip_editor_view(
    ui: &mut Ui,
    st: &mut ClipsUiState,
    modals_open: bool,
) -> Vec<ClipsEvent> {
    let mut events = Vec::new();
    let busy = st.busy;
    let status_msg = st.status_msg.clone();
    let error_msg = st.error_msg.clone();

    let Some(ed) = st.editor.as_mut() else {
        return events;
    };

    // Spacebar toggles playback cleanly only when no modal or text input has keyboard focus
    if !ed.show_share_modal
        && !modals_open
        && !ui.ctx().wants_keyboard_input()
        && ui.input(|i| i.key_pressed(egui::Key::Space))
    {
        events.push(ClipsEvent::EditorPlayToggle);
    }

    // Top Editor Bar
    apple_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            if ui
                .add(
                    egui::Button::new(RichText::new("< Back to Clips").size(11.5))
                        .corner_radius(CornerRadius::same(7)),
                )
                .clicked()
            {
                events.push(ClipsEvent::CloseClipEditor);
            }

            ui.add_space(8.0);
            ui.label(
                RichText::new(&ed.media.name)
                    .strong()
                    .size(13.0)
                    .color(TEXT_PRIMARY),
            );
            ui.label(
                RichText::new(format!(
                    "· {} · {}",
                    format_timecode(ed.media.duration_sec),
                    format_size(ed.media.size_bytes)
                ))
                .size(11.2)
                .color(TEXT_MUTED),
            );

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let share_btn = egui::Button::new(
                    RichText::new("Share / Export to Discord")
                        .strong()
                        .size(12.0)
                        .color(Color32::WHITE),
                )
                .fill(ACCENT_BLUE)
                .corner_radius(CornerRadius::same(8))
                .min_size(vec2(175.0, 28.0));

                if ui.add_enabled(!busy, share_btn).clicked() {
                    ed.show_share_modal = true;
                }

                if ui
                    .add(
                        egui::Button::new(RichText::new("Open Player").size(11.0))
                            .corner_radius(CornerRadius::same(7)),
                    )
                    .clicked()
                {
                    events.push(ClipsEvent::PlayClipExternal(ed.media.path.clone()));
                }
            });
        });

        if !error_msg.is_empty() || !status_msg.is_empty() {
            ui.add_space(6.0);
            if !error_msg.is_empty() {
                ui.label(RichText::new(&error_msg).size(11.2).color(DANGER_RED));
            } else {
                ui.label(RichText::new(&status_msg).size(11.2).color(if busy {
                    ACCENT_CYAN
                } else {
                    ACCENT_GREEN
                }));
            }
        }
    });

    ui.add_space(10.0);

    // Center 16:9 Live Video Preview Stage
    let avail = ui.available_size();
    let timeline_reserve = 195.0;
    let max_h = (avail.y - timeline_reserve).clamp(180.0, 440.0);
    let max_w = (avail.x - 16.0).max(320.0);
    let mut stage_w = max_w.min(max_h * 16.0 / 9.0);
    let mut stage_h = stage_w * 9.0 / 16.0;
    if stage_h > max_h {
        stage_h = max_h;
        stage_w = stage_h * 16.0 / 9.0;
    }

    ui.vertical_centered(|ui| {
        let (stage_r, stage_resp) = ui.allocate_exact_size(vec2(stage_w, stage_h), Sense::click());
        let p = ui.painter();
        p.rect_filled(
            stage_r,
            CornerRadius::same(12),
            Color32::from_rgb(10, 12, 16),
        );

        // While actively scrubbing the timeline, show the instant nearest filmstrip frame for crisp feedback
        let mut drew_tex = false;
        let scrubbing = ed.drag != TimelineDrag::None;
        if scrubbing && !ed.filmstrip_tex.is_empty() {
            let frac = (ed.playhead_sec / ed.media.duration_sec.max(0.1)).clamp(0.0, 1.0);
            let idx = ((frac * (ed.filmstrip_tex.len() - 1) as f32).round() as usize)
                .min(ed.filmstrip_tex.len() - 1);
            p.image(
                ed.filmstrip_tex[idx].id(),
                stage_r,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            drew_tex = true;
        } else if let Some(tex) = &ed.preview_tex {
            p.image(
                tex.id(),
                stage_r,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            drew_tex = true;
        } else if !ed.filmstrip_tex.is_empty() {
            let frac = (ed.playhead_sec / ed.media.duration_sec.max(0.1)).clamp(0.0, 1.0);
            let idx = ((frac * (ed.filmstrip_tex.len() - 1) as f32).round() as usize)
                .min(ed.filmstrip_tex.len() - 1);
            p.image(
                ed.filmstrip_tex[idx].id(),
                stage_r,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            drew_tex = true;
        }
        if !drew_tex {
            p.text(
                stage_r.center(),
                Align2::CENTER_CENTER,
                "Loading video preview...",
                FontId::proportional(13.0),
                TEXT_MUTED,
            );
        }

        p.rect_stroke(
            stage_r,
            CornerRadius::same(12),
            Stroke::new(1.0_f32, BORDER_STRONG),
            StrokeKind::Inside,
        );

        // Subtle Play overlay when paused
        if !ed.is_playing && stage_resp.hovered() {
            p.circle_filled(
                stage_r.center(),
                28.0,
                Color32::from_rgba_unmultiplied(0, 0, 0, 155),
            );
            let c = stage_r.center();
            p.add(egui::Shape::convex_polygon(
                vec![
                    pos2(c.x - 7.0, c.y - 11.0),
                    pos2(c.x - 7.0, c.y + 11.0),
                    pos2(c.x + 12.0, c.y),
                ],
                Color32::WHITE,
                Stroke::NONE,
            ));
        }

        // Bottom-right live timecode pill
        let tc = format!(
            "{} / {}",
            format_timecode(ed.playhead_sec),
            format_timecode(ed.media.duration_sec)
        );
        draw_thumb_pill(
            p,
            pos2(stage_r.max.x - 94.0, stage_r.max.y - 24.0),
            &tc,
            Color32::WHITE,
        );

        if stage_resp.clicked() {
            events.push(ClipsEvent::EditorPlayToggle);
        }
    });

    ui.add_space(10.0);

    // Bottom Timeline & Trim Card
    apple_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());

        let dur = ed.media.duration_sec.max(0.2);
        let sel_dur = (ed.end_sec - ed.start_sec).max(0.2);

        // Transport & Trim Readout Row
        ui.horizontal_wrapped(|ui| {
            let play_btn = egui::Button::new(
                RichText::new(if ed.is_playing { "Pause" } else { "Play Cut" })
                    .strong()
                    .color(Color32::WHITE),
            )
            .fill(if ed.is_playing {
                ACCENT_AMBER
            } else {
                ACCENT_BLUE
            })
            .corner_radius(CornerRadius::same(7))
            .min_size(vec2(86.0, 26.0));
            if ui.add(play_btn).clicked() {
                events.push(ClipsEvent::EditorPlayToggle);
            }

            ui.add_space(10.0);
            ui.label(
                RichText::new(format!("IN {}", format_timecode(ed.start_sec)))
                    .size(11.5)
                    .color(ACCENT_CYAN),
            );
            if ui.small_button("-0.5s").clicked() {
                ed.start_sec = (ed.start_sec - 0.5).max(0.0);
                ed.playhead_sec = ed.start_sec;
                events.push(ClipsEvent::EditorSeek(ed.playhead_sec));
            }
            if ui.small_button("+0.5s").clicked() {
                ed.start_sec = (ed.start_sec + 0.5).min((ed.end_sec - 0.4).max(0.0));
                ed.playhead_sec = ed.start_sec;
                events.push(ClipsEvent::EditorSeek(ed.playhead_sec));
            }

            ui.add_space(12.0);
            ui.label(
                RichText::new(format!("Duration: {}", format_timecode(sel_dur)))
                    .strong()
                    .size(11.8)
                    .color(TEXT_PRIMARY),
            );

            ui.add_space(12.0);
            ui.label(
                RichText::new(format!("OUT {}", format_timecode(ed.end_sec)))
                    .size(11.5)
                    .color(ACCENT_CYAN),
            );
            if ui.small_button("-0.5s").clicked() {
                ed.end_sec = (ed.end_sec - 0.5).max((ed.start_sec + 0.4).min(dur));
                ed.playhead_sec = ed.end_sec;
                events.push(ClipsEvent::EditorSeek(ed.playhead_sec));
            }
            if ui.small_button("+0.5s").clicked() {
                ed.end_sec = (ed.end_sec + 0.5).min(dur);
                ed.playhead_sec = ed.end_sec;
                events.push(ClipsEvent::EditorSeek(ed.playhead_sec));
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("Reset Cut").clicked() {
                    ed.start_sec = 0.0;
                    ed.end_sec = dur;
                    ed.playhead_sec = 0.0;
                    events.push(ClipsEvent::EditorSeek(0.0));
                }
            });
        });

        ui.add_space(8.0);

        // Visual Filmstrip Trim Timeline (Draggable IN, OUT & Playhead!)
        let tl_w = ui.available_width().max(260.0);
        let tl_h = 68.0;
        let (tl_r, tl_resp) = ui.allocate_exact_size(vec2(tl_w, tl_h), Sense::click_and_drag());
        let p = ui.painter();

        p.rect_filled(tl_r, CornerRadius::same(8), BG_WELL);

        // Draw filmstrip tiles edge-to-edge
        if !ed.filmstrip_tex.is_empty() {
            let n = ed.filmstrip_tex.len();
            let tile_w = tl_r.width() / n as f32;
            for (i, tex) in ed.filmstrip_tex.iter().enumerate() {
                let x0 = tl_r.min.x + i as f32 * tile_w;
                let tile_r =
                    Rect::from_min_max(pos2(x0, tl_r.min.y), pos2(x0 + tile_w, tl_r.max.y));
                p.image(
                    tex.id(),
                    tile_r,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
        }

        let in_x = tl_r.min.x + (ed.start_sec / dur).clamp(0.0, 1.0) * tl_r.width();
        let out_x = tl_r.min.x + (ed.end_sec / dur).clamp(0.0, 1.0) * tl_r.width();
        let play_x = tl_r.min.x + (ed.playhead_sec / dur).clamp(0.0, 1.0) * tl_r.width();

        // Dim outer trimmed-away regions
        let dim = Color32::from_rgba_unmultiplied(8, 10, 14, 185);
        if in_x > tl_r.min.x {
            p.rect_filled(
                Rect::from_min_max(tl_r.min, pos2(in_x, tl_r.max.y)),
                CornerRadius::ZERO,
                dim,
            );
        }
        if out_x < tl_r.max.x {
            p.rect_filled(
                Rect::from_min_max(pos2(out_x, tl_r.min.y), tl_r.max),
                CornerRadius::ZERO,
                dim,
            );
        }

        // Active selection border
        let sel_r = Rect::from_min_max(pos2(in_x, tl_r.min.y), pos2(out_x, tl_r.max.y));
        p.rect_stroke(
            sel_r,
            CornerRadius::same(4),
            Stroke::new(2.2_f32, ACCENT_BLUE),
            StrokeKind::Inside,
        );

        // Tall draggable IN and OUT trim handles
        let handle_w = 10.0;
        let in_handle = Rect::from_center_size(pos2(in_x, tl_r.center().y), vec2(handle_w, tl_h));
        let out_handle = Rect::from_center_size(pos2(out_x, tl_r.center().y), vec2(handle_w, tl_h));
        p.rect_filled(in_handle, CornerRadius::same(4), ACCENT_BLUE);
        p.rect_filled(out_handle, CornerRadius::same(4), ACCENT_BLUE);
        for hx in [in_x, out_x] {
            p.line_segment(
                [
                    pos2(hx, tl_r.center().y - 11.0),
                    pos2(hx, tl_r.center().y + 11.0),
                ],
                Stroke::new(2.0_f32, Color32::WHITE),
            );
        }

        // Crisp white Playhead cursor line
        p.line_segment(
            [
                pos2(play_x, tl_r.min.y - 2.0),
                pos2(play_x, tl_r.max.y + 2.0),
            ],
            Stroke::new(2.2_f32, Color32::WHITE),
        );
        p.circle_filled(pos2(play_x, tl_r.min.y + 4.0), 4.5, Color32::WHITE);

        // Pointer interaction for IN / OUT / Playhead scrubbing
        if let Some(pos) = tl_resp.interact_pointer_pos() {
            let t = (((pos.x - tl_r.min.x) / tl_r.width()).clamp(0.0, 1.0)) * dur;
            if tl_resp.drag_started() || tl_resp.clicked() {
                if (pos.x - in_x).abs() <= 14.0 {
                    ed.drag = TimelineDrag::InHandle;
                } else if (pos.x - out_x).abs() <= 14.0 {
                    ed.drag = TimelineDrag::OutHandle;
                } else {
                    ed.drag = TimelineDrag::Playhead;
                }
            }
            if tl_resp.dragged() || tl_resp.clicked() {
                match ed.drag {
                    TimelineDrag::InHandle => {
                        ed.start_sec = t.min((ed.end_sec - 0.3).max(0.0));
                        ed.playhead_sec = ed.start_sec;
                    }
                    TimelineDrag::OutHandle => {
                        ed.end_sec = t.max((ed.start_sec + 0.3).min(dur));
                        ed.playhead_sec = ed.end_sec;
                    }
                    TimelineDrag::Playhead | TimelineDrag::None => {
                        ed.playhead_sec = t.clamp(ed.start_sec, ed.end_sec);
                    }
                }
                // Show instant filmstrip frame immediately while dragging, and request crisp seek frame when moved >0.15s
                if (ed.playhead_sec - ed.last_seek_sent).abs() >= 0.15 || tl_resp.clicked() {
                    ed.last_seek_sent = ed.playhead_sec;
                    events.push(ClipsEvent::EditorSeek(ed.playhead_sec));
                }
            }
        }
        if tl_resp.drag_stopped() {
            if ed.drag != TimelineDrag::None {
                ed.last_seek_sent = ed.playhead_sec;
                events.push(ClipsEvent::EditorSeek(ed.playhead_sec));
            }
            ed.drag = TimelineDrag::None;
        }
    });

    // Share / Export to Discord Compression Tier Modal
    if ed.show_share_modal {
        let ctx = ui.ctx().clone();
        if modal_escape_pressed(&ctx) {
            ed.show_share_modal = false;
        }
    }
    if ed.show_share_modal {
        let ctx = ui.ctx().clone();
        let backdrop_clicked = draw_modal_backdrop(&ctx, "clip_share_backdrop");
        let screen = ctx.screen_rect();
        let modal_w = (screen.width() - 48.0).clamp(340.0, 440.0);
        let modal_h = (screen.height() - 64.0).clamp(320.0, 395.0);
        let mut open = true;
        let sel_dur = (ed.end_sec - ed.start_sec).max(0.2);
        let win_resp = egui::Window::new("Share Clip to Discord")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .fixed_size([modal_w, modal_h])
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(BG_PANEL)
                    .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(egui::Margin::same(18)),
            )
            .show(&ctx, |ui| {
                ui.label(
                    RichText::new("Choose Discord Compression Level")
                        .strong()
                        .size(13.5)
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(format!(
                        "Trimmed selection: {} -> {} ({:.1}s) · Hardware GPU encoding",
                        format_timecode(ed.start_sec),
                        format_timecode(ed.end_sec),
                        sel_dur
                    ))
                    .size(11.2)
                    .color(TEXT_MUTED),
                );

                ui.add_space(10.0);

                for tier in DiscordTier::ALL {
                    let active = ed.selected_tier == tier;
                    let card_bg = if active {
                        Color32::from_rgba_unmultiplied(10, 132, 255, 34)
                    } else {
                        BG_CARD
                    };
                    let stroke_col = if active { ACCENT_BLUE } else { BORDER_HAIRLINE };

                    let resp = egui::Frame::new()
                        .fill(card_bg)
                        .stroke(Stroke::new(
                            if active { 1.5_f32 } else { 1.0_f32 },
                            stroke_col,
                        ))
                        .corner_radius(CornerRadius::same(9))
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(tier.label())
                                        .strong()
                                        .size(12.5)
                                        .color(if active { Color32::WHITE } else { TEXT_PRIMARY }),
                                );
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(tier.subtitle())
                                        .size(11.2)
                                        .color(TEXT_SECONDARY),
                                );
                            });
                        })
                        .response
                        .interact(Sense::click());
                    if resp.clicked() {
                        ed.selected_tier = tier;
                    }
                    ui.add_space(5.0);
                }

                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "Output estimate: {}",
                        ed.selected_tier.estimate_summary(sel_dur)
                    ))
                    .size(11.0)
                    .color(ACCENT_CYAN),
                );

                ui.add_space(10.0);
                let go_btn = egui::Button::new(
                    RichText::new(if busy {
                        "Compressing on GPU..."
                    } else {
                        "Compress & Open Drag-Drop Window"
                    })
                    .strong()
                    .color(Color32::WHITE),
                )
                .fill(if busy { BG_WELL } else { ACCENT_BLUE })
                .corner_radius(CornerRadius::same(9))
                .min_size(vec2(ui.available_width(), 34.0));

                if ui.add_enabled(!busy, go_btn).clicked() {
                    events.push(ClipsEvent::EditorExportDiscord {
                        path: ed.media.path.clone(),
                        start_sec: ed.start_sec,
                        end_sec: ed.end_sec,
                        tier: ed.selected_tier,
                    });
                    ed.show_share_modal = false;
                }
            });

        if let Some(ir) = win_resp {
            ctx.move_to_top(ir.response.layer_id);
        }
        if !open || (backdrop_clicked && !ctx.memory(|m| m.any_popup_open())) {
            ed.show_share_modal = false;
        }
    }

    events
}

// ============================================================================
// 2. Floating Always-On-Top "Drop to Discord" Popup Window (Native Windows DoDragDrop!)
// ============================================================================

pub fn render_discord_drop_popup_viewport(
    ctx: &egui::Context,
    st: &mut ClipsUiState,
) -> Vec<ClipsEvent> {
    let mut events = Vec::new();
    let Some(popup) = st.drop_popup.clone() else {
        return events;
    };

    st.poll_loaded_thumbs(ctx);
    let thumb_id = popup
        .clip
        .thumb_path
        .as_deref()
        .and_then(|tp| st.thumb_cache.ensure_thumb(ctx, tp));

    let vp_id = egui::ViewportId::from_hash_of("jimpee_discord_drop_popup");
    let builder = egui::ViewportBuilder::default()
        .with_title("JIMPEE — Drop to Discord")
        .with_inner_size([360.0, 290.0])
        .with_resizable(false)
        .with_always_on_top();

    ctx.show_viewport_immediate(vp_id, builder, |vp_ctx, _class| {
        if vp_ctx.input(|i| i.viewport().close_requested()) {
            events.push(ClipsEvent::CloseDropPopup);
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG_ROOT)
                    .inner_margin(egui::Margin::same(14)),
            )
            .show(vp_ctx, |ui| {
                ui.horizontal(|ui| {
                    status_dot(ui, ACCENT_GREEN, true);
                    ui.label(
                        RichText::new("Ready for Discord")
                            .strong()
                            .size(13.5)
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} · {}",
                                format_size(popup.clip.size_bytes),
                                format_duration(popup.clip.duration_sec)
                            ))
                            .size(11.2)
                            .color(ACCENT_GREEN),
                        );
                    });
                });

                ui.add_space(10.0);

                // Interactive OS-level Drag-and-Drop Zone (grab & drag straight onto Discord!)
                let zone_w = ui.available_width();
                let zone_h = 152.0;
                let (zone_r, zone_resp) =
                    ui.allocate_exact_size(vec2(zone_w, zone_h), Sense::click_and_drag());
                let p = ui.painter();

                let hovered = zone_resp.hovered();
                p.rect_filled(
                    zone_r,
                    CornerRadius::same(12),
                    if hovered {
                        Color32::from_rgba_unmultiplied(10, 132, 255, 28)
                    } else {
                        BG_CARD
                    },
                );
                p.rect_stroke(
                    zone_r,
                    CornerRadius::same(12),
                    Stroke::new(
                        if hovered { 2.0_f32 } else { 1.4_f32 },
                        if hovered { ACCENT_BLUE } else { BORDER_STRONG },
                    ),
                    StrokeKind::Inside,
                );

                // Thumbnail inside the draggable card
                let tw = 164.0;
                let th = 92.0;
                let thumb_r = Rect::from_center_size(
                    pos2(zone_r.center().x, zone_r.min.y + 56.0),
                    vec2(tw, th),
                );
                p.rect_filled(thumb_r, CornerRadius::same(7), BG_WELL);
                if let Some(tid) = thumb_id {
                    p.image(
                        tid,
                        thumb_r,
                        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                }
                p.rect_stroke(
                    thumb_r,
                    CornerRadius::same(7),
                    Stroke::new(1.0_f32, BORDER_HAIRLINE),
                    StrokeKind::Inside,
                );

                p.text(
                    pos2(zone_r.center().x, zone_r.max.y - 30.0),
                    Align2::CENTER_CENTER,
                    "Drag & Drop this clip into Discord",
                    FontId::proportional(12.2),
                    Color32::WHITE,
                );
                let short_name = truncate_end(&popup.clip.name, 36);
                p.text(
                    pos2(zone_r.center().x, zone_r.max.y - 13.0),
                    Align2::CENTER_CENTER,
                    format!("{short_name}.mp4 ({})", popup.tier.label()),
                    FontId::proportional(10.5),
                    TEXT_MUTED,
                );

                if zone_resp.drag_started() {
                    events.push(ClipsEvent::DragDropClipToDiscord(popup.clip.path.clone()));
                }

                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    let copy_btn = egui::Button::new(
                        RichText::new("Copy File (Ctrl+V in Discord)")
                            .size(11.2)
                            .color(Color32::WHITE),
                    )
                    .fill(ACCENT_BLUE)
                    .corner_radius(CornerRadius::same(7))
                    .min_size(vec2(195.0, 28.0));

                    if ui.add(copy_btn).clicked() {
                        events.push(ClipsEvent::CopyClipFileToClipboard(popup.clip.path.clone()));
                    }

                    if ui
                        .add(
                            egui::Button::new(RichText::new("Folder").size(11.0))
                                .corner_radius(CornerRadius::same(7))
                                .min_size(vec2(62.0, 28.0)),
                        )
                        .clicked()
                    {
                        events.push(ClipsEvent::RevealClip(popup.clip.path.clone()));
                    }

                    if ui
                        .add(
                            egui::Button::new(RichText::new("Close").size(11.0))
                                .corner_radius(CornerRadius::same(7))
                                .min_size(vec2(56.0, 28.0)),
                        )
                        .clicked()
                    {
                        events.push(ClipsEvent::CloseDropPopup);
                    }
                });

                if !popup.feedback.is_empty() {
                    ui.add_space(5.0);
                    ui.label(RichText::new(&popup.feedback).size(10.8).color(ACCENT_CYAN));
                }
            });
    });

    events
}

// ============================================================================
// 3. Clips Gallery View (Instant Replay Controls + 16:9 Clip Cards)
// ============================================================================

fn render_clips_gallery_view(
    ui: &mut Ui,
    st: &mut ClipsUiState,
    cfg: &mut ClipsConfig,
    rt: &ClipsRuntimeState,
    tools: &StudioToolsStatus,
) -> Vec<ClipsEvent> {
    let mut events = Vec::new();
    let ctx = ui.ctx().clone();

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 1. Instant Replay Control Card
            apple_card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());

                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("Instant Replay")
                            .strong()
                            .size(13.5)
                            .color(TEXT_PRIMARY),
                    );
                    help_tip(
                        ui,
                        "Continuously buffers the last 15–120 seconds of gameplay directly on your GPU (DXGI Desktop Duplication + NVENC/AMF/QSV) with near-zero CPU/FPS impact and 100% anti-cheat safety.",
                    );

                    let detecting =
                        rt.encoder_label.is_empty() || rt.encoder_label == "Detecting GPU...";
                    let (badge_txt, enc_col, badge_tip) = if detecting {
                        (
                            "Detecting GPU...".to_string(),
                            TEXT_MUTED,
                            "Probing available GPU hardware encoders (AMD AMF / NVIDIA NVENC / Intel QSV)...".to_string(),
                        )
                    } else if rt.is_hardware_gpu && rt.is_zero_copy {
                        let adapter_note = if rt.gpu_adapter_name.is_empty() {
                            String::new()
                        } else {
                            format!("\nGPU Adapter: {}", rt.gpu_adapter_name)
                        };
                        (
                            format!("{} · Zero-Copy", rt.encoder_label),
                            ACCENT_GREEN,
                            format!(
                                "True Zero-Copy D3D11 hardware pipeline ({}). Frames stay in GPU VRAM from desktop capture through encoding for minimal CPU & FPS impact.{adapter_note}",
                                rt.encoder_codec
                            ),
                        )
                    } else if rt.is_hardware_gpu {
                        let adapter_note = if rt.gpu_adapter_name.is_empty() {
                            String::new()
                        } else {
                            format!("\nGPU Adapter: {}", rt.gpu_adapter_name)
                        };
                        (
                            format!("{} · Compat", rt.encoder_label),
                            ACCENT_CYAN,
                            format!(
                                "Hardware GPU encoding ({}) in compatibility mode (automatic fallback when Zero-Copy D3D11 isn't supported by the active display/driver).{adapter_note}",
                                rt.encoder_codec
                            ),
                        )
                    } else {
                        (
                            rt.encoder_label.clone(),
                            ACCENT_AMBER,
                            "Running on CPU software x264 fallback. Update your GPU driver or click Re-detect GPU below to use hardware AMD AMF / NVIDIA NVENC / Intel QSV.".to_string(),
                        )
                    };
                    egui::Frame::new()
                        .fill(BG_WELL)
                        .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(8, 2))
                        .show(ui, |ui| {
                            ui.label(RichText::new(badge_txt).size(10.8).color(enc_col))
                                .on_hover_text(badge_tip);
                        });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !tools.ready() {
                            let btn = egui::Button::new(
                                RichText::new("Install FFmpeg (Portable)")
                                    .size(11.2)
                                    .color(Color32::WHITE),
                            )
                            .fill(ACCENT_BLUE)
                            .corner_radius(CornerRadius::same(8));
                            if ui.add_enabled(!st.busy, btn).clicked() {
                                events.push(ClipsEvent::InstallTools);
                            }
                        } else {
                            let save_label = if cfg.save_hotkey.trim().is_empty() {
                                "Save Clip Now".to_string()
                            } else {
                                format!("Save Clip ({})", cfg.save_hotkey)
                            };
                            let save_btn = egui::Button::new(
                                RichText::new(save_label)
                                    .size(11.5)
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(if rt.running && !st.busy {
                                ACCENT_BLUE
                            } else {
                                BG_WELL
                            })
                            .corner_radius(CornerRadius::same(8))
                            .min_size(vec2(142.0, 28.0));

                            if ui.add_enabled(rt.running && !st.busy, save_btn).clicked() {
                                events.push(ClipsEvent::SaveReplayNow);
                            }

                            ui.add_space(6.0);
                            if apple_toggle(ui, &mut cfg.enabled, true).changed() {
                                events.push(ClipsEvent::ToggleReplay);
                            }

                            ui.add_space(4.0);
                            let (status_txt, dot_col) = if rt.running {
                                (
                                    format!(
                                        "Live · {:.0}s / {}s",
                                        rt.buffered_seconds, cfg.buffer_seconds
                                    ),
                                    ACCENT_GREEN,
                                )
                            } else {
                                ("Replay Off".to_string(), TEXT_MUTED)
                            };
                            ui.label(RichText::new(status_txt).size(11.3).color(dot_col));
                            status_dot(ui, dot_col, rt.running);
                        }
                    });
                });

                ui.add_space(10.0);

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.label(RichText::new("Buffer").size(11.2).color(TEXT_SECONDARY));
                        if draw_pill_selector(
                            ui,
                            &[(15, "15s"), (30, "30s"), (60, "60s"), (120, "2m")],
                            &mut cfg.buffer_seconds,
                        ) {
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: true,
                            });
                        }
                    });

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.label(RichText::new("Res").size(11.2).color(TEXT_SECONDARY));
                        if draw_pill_selector(
                            ui,
                            &[(0, "Native"), (1080, "1080p"), (720, "720p")],
                            &mut cfg.max_height,
                        ) {
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: true,
                            });
                        }
                    });

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.label(RichText::new("FPS").size(11.2).color(TEXT_SECONDARY));
                        if draw_pill_selector(ui, &[(60, "60"), (30, "30")], &mut cfg.fps) {
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: true,
                            });
                        }
                    });

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.label(RichText::new("Quality").size(11.2).color(TEXT_SECONDARY));
                        let mut q_idx = match cfg.quality.as_str() {
                            "High" => 0u32,
                            "Compact" => 2u32,
                            _ => 1u32,
                        };
                        if draw_pill_selector(
                            ui,
                            &[(0, "High"), (1, "Balanced"), (2, "Compact")],
                            &mut q_idx,
                        ) {
                            cfg.quality = match q_idx {
                                0 => "High".into(),
                                2 => "Compact".into(),
                                _ => "Balanced".into(),
                            };
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: true,
                            });
                        }
                    });

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.label(RichText::new("Encoder").size(11.2).color(TEXT_SECONDARY));
                        let mut enc_idx = match cfg.encoder_preference.as_str() {
                            "amf" => 1u32,
                            "nvenc" => 2u32,
                            "qsv" => 3u32,
                            "cpu" => 4u32,
                            _ => 0u32,
                        };
                        if draw_pill_selector(
                            ui,
                            &[
                                (0, "Auto"),
                                (1, "AMD AMF"),
                                (2, "NVENC"),
                                (3, "QSV"),
                                (4, "CPU"),
                            ],
                            &mut enc_idx,
                        ) {
                            cfg.encoder_preference = match enc_idx {
                                1 => "amf".into(),
                                2 => "nvenc".into(),
                                3 => "qsv".into(),
                                4 => "cpu".into(),
                                _ => "auto".into(),
                            };
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: true,
                            });
                        }
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Re-detect").size(10.6))
                                    .corner_radius(CornerRadius::same(6)),
                            )
                            .on_hover_text(
                                "Re-probe GPU hardware encoders (AMD AMF / NVIDIA NVENC / Intel QSV) and reset zero-copy pipeline",
                            )
                            .clicked()
                        {
                            events.push(ClipsEvent::RedetectGpu);
                        }
                    });
                });

                ui.add_space(8.0);

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;

                    if ui
                        .checkbox(&mut cfg.capture_desktop_audio, "Game / PC Audio")
                        .changed()
                    {
                        events.push(ClipsEvent::ConfigChanged {
                            restart_recorder: true,
                        });
                    }
                    if ui
                        .checkbox(&mut cfg.capture_mic_audio, "Mic (Post-AI & Soundboard)")
                        .on_hover_text(
                            "Records your microphone after Direct Mic APO AI Noise Cancellation, Noise Gate, and Soundboard injection.",
                        )
                        .changed()
                    {
                        events.push(ClipsEvent::ConfigChanged {
                            restart_recorder: true,
                        });
                    }
                    if ui.checkbox(&mut cfg.save_sound, "Save Chime").changed() {
                        events.push(ClipsEvent::ConfigChanged {
                            restart_recorder: false,
                        });
                    }

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.label(RichText::new("Hotkey").size(11.2).color(TEXT_SECONDARY));
                        let hk_resp = ui.add(
                            egui::TextEdit::singleline(&mut cfg.save_hotkey).desired_width(82.0),
                        );
                        let enter =
                            hk_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if enter
                            || ui
                                .add(
                                    egui::Button::new(RichText::new("Set").size(10.8))
                                        .corner_radius(CornerRadius::same(6)),
                                )
                                .clicked()
                        {
                            events.push(ClipsEvent::HotkeyChanged);
                        }
                    });
                });

                if !rt.last_error.is_empty() || !st.error_msg.is_empty() || !st.status_msg.is_empty() {
                    ui.add_space(8.0);
                    if !st.error_msg.is_empty() {
                        ui.label(RichText::new(&st.error_msg).size(11.2).color(DANGER_RED));
                    } else if !rt.last_error.is_empty() {
                        ui.label(RichText::new(&rt.last_error).size(11.2).color(ACCENT_AMBER));
                    } else if !st.status_msg.is_empty() {
                        ui.label(
                            RichText::new(&st.status_msg)
                                .size(11.2)
                                .color(if st.busy { ACCENT_CYAN } else { ACCENT_GREEN }),
                        );
                    }
                }
            });

            ui.add_space(12.0);

            // 2. Gallery Header
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("Saved Clips ({})", st.clips.len()))
                        .strong()
                        .size(13.0)
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new("· Click any clip to trim & share directly to Discord")
                        .size(11.0)
                        .color(TEXT_MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Open Folder").size(11.2))
                                .corner_radius(CornerRadius::same(7)),
                        )
                        .clicked()
                    {
                        events.push(ClipsEvent::OpenClipsFolder);
                    }
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Refresh").size(11.2))
                                .corner_radius(CornerRadius::same(7)),
                        )
                        .clicked()
                    {
                        events.push(ClipsEvent::RefreshGallery);
                    }
                });
            });

            ui.add_space(8.0);

            // 3. Saved Clips Grid or Empty State
            if st.clips.is_empty() {
                apple_card_frame().show(ui, |ui| {
                    let avail = ui.available_size();
                    ui.set_min_size(vec2((avail.x - 4.0).max(240.0), (avail.y - 8.0).max(250.0)));
                    ui.vertical_centered(|ui| {
                        ui.add_space(64.0);
                        ui.label(
                            RichText::new("No Clips Saved Yet")
                                .size(16.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(
                                "1. Toggle Instant Replay ON above (runs directly on your GPU — near-zero FPS impact)",
                            )
                            .size(12.0)
                            .color(TEXT_SECONDARY),
                        );
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new(format!(
                                "2. Press {} anytime in-game to save the last {}s with Game Audio + AI Mic",
                                cfg.save_hotkey, cfg.buffer_seconds
                            ))
                            .size(12.0)
                            .color(TEXT_SECONDARY),
                        );
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new(
                                "3. Click any saved clip to trim it on the timeline & drag-and-drop straight to Discord",
                            )
                            .size(12.0)
                            .color(TEXT_SECONDARY),
                        );
                    });
                });
            } else {
                let avail_w = ui.available_width();
                let cols = if avail_w >= 1320.0 {
                    4
                } else if avail_w >= 920.0 {
                    3
                } else if avail_w >= 580.0 {
                    2
                } else {
                    1
                };
                let gap = 12.0;
                let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).max(240.0);

                let busy = st.busy;
                let ClipsUiState {
                    clips,
                    thumb_cache,
                    confirm_delete_path,
                    ..
                } = st;

                for row in clips.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for clip in row {
                            egui::Frame::new()
                                .fill(BG_CARD)
                                .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                                .corner_radius(CornerRadius::same(12))
                                .inner_margin(egui::Margin::same(10))
                                .show(ui, |ui| {
                                    let inner_w = (card_w - 22.0).max(200.0);
                                    ui.vertical(|ui| {
                                        ui.set_width(inner_w);
                                        let thumb_w = inner_w;
                                        let thumb_h = (thumb_w * 9.0 / 16.0).round();

                                        let (thumb_r, thumb_resp) = ui.allocate_exact_size(
                                            vec2(thumb_w, thumb_h),
                                            Sense::click(),
                                        );
                                        let p = ui.painter();
                                        p.rect_filled(thumb_r, CornerRadius::same(8), BG_WELL);

                                        if let Some(tp) = &clip.thumb_path {
                                            if let Some(tex_id) = thumb_cache.ensure_thumb(&ctx, tp)
                                            {
                                                p.image(
                                                    tex_id,
                                                    thumb_r,
                                                    Rect::from_min_max(
                                                        pos2(0.0, 0.0),
                                                        pos2(1.0, 1.0),
                                                    ),
                                                    Color32::WHITE,
                                                );
                                            }
                                        }
                                        p.rect_stroke(
                                            thumb_r,
                                            CornerRadius::same(8),
                                            Stroke::new(
                                                1.0_f32,
                                                if thumb_resp.hovered() {
                                                    ACCENT_BLUE
                                                } else {
                                                    BORDER_HAIRLINE
                                                },
                                            ),
                                            StrokeKind::Inside,
                                        );

                                        if thumb_resp.hovered() {
                                            p.circle_filled(
                                                thumb_r.center(),
                                                20.0,
                                                Color32::from_rgba_unmultiplied(0, 0, 0, 155),
                                            );
                                            let c = thumb_r.center();
                                            p.add(egui::Shape::convex_polygon(
                                                vec![
                                                    pos2(c.x - 5.0, c.y - 8.0),
                                                    pos2(c.x - 5.0, c.y + 8.0),
                                                    pos2(c.x + 9.0, c.y),
                                                ],
                                                Color32::WHITE,
                                                Stroke::NONE,
                                            ));
                                        }

                                        let under_10mb = clip.size_bytes <= 10 * 1024 * 1024;
                                        draw_thumb_pill(
                                            p,
                                            pos2(thumb_r.min.x + 6.0, thumb_r.max.y - 22.0),
                                            &format_size(clip.size_bytes),
                                            if under_10mb {
                                                ACCENT_GREEN
                                            } else {
                                                Color32::WHITE
                                            },
                                        );
                                        if clip.duration_sec > 0.1 {
                                            let dur_txt = format_duration(clip.duration_sec);
                                            draw_thumb_pill(
                                                p,
                                                pos2(thumb_r.max.x - 48.0, thumb_r.max.y - 22.0),
                                                &dur_txt,
                                                Color32::WHITE,
                                            );
                                        }
                                        if clip.is_discord_compressed || under_10mb {
                                            draw_thumb_pill(
                                                p,
                                                pos2(thumb_r.min.x + 6.0, thumb_r.min.y + 6.0),
                                                "Discord Ready",
                                                ACCENT_GREEN,
                                            );
                                        }

                                        // Clicking thumbnail opens the Clip Video Editor!
                                        if thumb_resp.clicked() {
                                            events.push(ClipsEvent::OpenClipEditor(
                                                clip.path.clone(),
                                            ));
                                        }

                                        ui.add_space(7.0);
                                        let title = truncate_end(&clip.name, 32);
                                        ui.label(
                                            RichText::new(title)
                                                .size(12.0)
                                                .strong()
                                                .color(TEXT_PRIMARY),
                                        );

                                        ui.add_space(6.0);
                                        let confirming_this = confirm_delete_path.as_deref()
                                            == Some(clip.path.as_str());
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0;
                                            ui.spacing_mut().item_spacing.y = 4.0;
                                            if ui
                                                .add_enabled(
                                                    !busy,
                                                    egui::Button::new(
                                                        RichText::new("Edit & Share")
                                                            .size(10.8)
                                                            .color(Color32::WHITE),
                                                    )
                                                    .fill(ACCENT_BLUE)
                                                    .corner_radius(CornerRadius::same(6)),
                                                )
                                                .on_hover_text(
                                                    "Open in Clip Video Editor to trim on the timeline & drag-drop to Discord",
                                                )
                                                .clicked()
                                            {
                                                events.push(ClipsEvent::OpenClipEditor(
                                                    clip.path.clone(),
                                                ));
                                            }
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("Audio").size(10.8),
                                                    )
                                                    .corner_radius(CornerRadius::same(6)),
                                                )
                                                .on_hover_text(
                                                    "Extract audio into Soundboard Studio to make a Soundboard pad",
                                                )
                                                .clicked()
                                            {
                                                events.push(
                                                    ClipsEvent::EditAudioInSoundboardStudio(
                                                        clip.path.clone(),
                                                    ),
                                                );
                                            }
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("Folder").size(10.8),
                                                    )
                                                    .corner_radius(CornerRadius::same(6)),
                                                )
                                                .clicked()
                                            {
                                                events.push(ClipsEvent::RevealClip(
                                                    clip.path.clone(),
                                                ));
                                            }
                                            if confirming_this {
                                                if ui
                                                    .add(
                                                        egui::Button::new(
                                                            RichText::new("Delete?")
                                                                .size(10.5)
                                                                .strong()
                                                                .color(Color32::WHITE),
                                                        )
                                                        .fill(DANGER_RED)
                                                        .corner_radius(CornerRadius::same(6)),
                                                    )
                                                    .on_hover_text(
                                                        "Click again to permanently delete this MP4 file",
                                                    )
                                                    .clicked()
                                                {
                                                    *confirm_delete_path = None;
                                                    events.push(ClipsEvent::DeleteClip(
                                                        clip.path.clone(),
                                                    ));
                                                }
                                                if ui
                                                    .add(
                                                        egui::Button::new(
                                                            RichText::new("Cancel").size(10.5),
                                                        )
                                                        .corner_radius(CornerRadius::same(6)),
                                                    )
                                                    .clicked()
                                                {
                                                    *confirm_delete_path = None;
                                                }
                                            } else if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("×")
                                                            .size(11.5)
                                                            .color(DANGER_RED),
                                                    )
                                                    .corner_radius(CornerRadius::same(6)),
                                                )
                                                .on_hover_text("Delete clip (click again to confirm)")
                                                .clicked()
                                            {
                                                *confirm_delete_path = Some(clip.path.clone());
                                            }
                                        });
                                    });
                                });
                        }
                    });
                    ui.add_space(gap);
                }
            }
        });

    events
}

fn draw_pill_selector(ui: &mut Ui, options: &[(u32, &str)], value: &mut u32) -> bool {
    let mut changed = false;
    egui::Frame::new()
        .fill(BG_WELL)
        .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(egui::Margin::same(2))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            for &(v, lbl) in options {
                let active = *value == v;
                let btn = egui::Button::new(RichText::new(lbl).size(10.8).color(if active {
                    Color32::WHITE
                } else {
                    TEXT_SECONDARY
                }))
                .fill(if active {
                    Color32::from_rgb(48, 51, 61)
                } else {
                    Color32::TRANSPARENT
                })
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(5));
                if ui.add(btn).clicked() && !active {
                    *value = v;
                    changed = true;
                }
            }
        });
    changed
}

fn draw_thumb_pill(p: &egui::Painter, top_left: egui::Pos2, text: &str, color: Color32) {
    let w = (text.len() as f32 * 6.0 + 10.0).max(38.0);
    let r = Rect::from_min_size(top_left, vec2(w, 16.0));
    p.rect_filled(
        r,
        CornerRadius::same(5),
        Color32::from_rgba_unmultiplied(12, 14, 18, 200),
    );
    p.text(
        r.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::proportional(10.0),
        color,
    );
}
