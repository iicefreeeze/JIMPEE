use crate::theme::*;
use crate::widgets::*;
use audio_core::{
    ClipAspectMode, ClipBookmark, ClipNleProject, ClipsConfig, ReplayMode, ReplayStorage,
};
use audio_windows::{
    compute_waveform_peaks, replay_estimate, ClipEditorMedia, ClipSidecarMeta, ClipTrackInfo,
    ClipsRuntimeState, DiscordTier, RgbFrame, SavedClipInfo, StudioToolsStatus,
};
use egui::{
    pos2, vec2, Align, Align2, Color32, ColorImage, CornerRadius, FontId, Id, Layout, Pos2, Rect,
    RichText, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui,
};
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_UNDO_HISTORY: usize = 50;
const AUDIO_MIX_DEBOUNCE_MS: u64 = 120;

#[derive(Debug, Clone)]
pub enum ClipsEvent {
    ToggleReplay,
    ConfigChanged { restart_recorder: bool },
    RedetectGpu,
    HotkeyChanged,
    SaveReplayNow,
    AddBookmark,
    RefreshGallery,
    OpenClipsFolder,
    InstallTools,
    OpenClipEditor(String),
    CloseClipEditor,
    EditorPlayToggle,
    EditorSeek(f32),
    RenderPreviewAudio,
    ExportNle { tier: Option<DiscordTier> },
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
    Playhead,
}

pub struct ClipEditorState {
    pub media: ClipEditorMedia,
    pub nle: ClipNleProject,
    pub nle_undo: Vec<ClipNleProject>,
    pub selected_seg: usize,
    pub has_separate_tracks: bool,
    pub track_info: ClipTrackInfo,
    pub audio_mix_dirty: bool,
    pub start_sec: f32,
    pub end_sec: f32,
    pub playhead_sec: f32,
    pub is_playing: bool,
    pub show_share_modal: bool,
    pub selected_tier: DiscordTier,
    pub preview_tex: Option<TextureHandle>,
    pub filmstrip_tex: Vec<TextureHandle>,
    pub waveform_peaks: Vec<f32>,
    pub preview_audio_48k: Arc<Vec<f32>>,
    pub audio_mix_dirty_since: Option<Instant>,
    pub audio_mix_rendering: bool,
    pub sidecar_game_name: String,
    drag: TimelineDrag,
    last_seek_sent: f32,
}

impl ClipEditorState {
    pub fn from_media(ctx: &egui::Context, media: ClipEditorMedia) -> Self {
        Self::from_loaded(
            ctx,
            media,
            ClipTrackInfo::default(),
            ClipSidecarMeta::default(),
        )
    }

    pub fn from_loaded(
        ctx: &egui::Context,
        media: ClipEditorMedia,
        track_info: ClipTrackInfo,
        sidecar: ClipSidecarMeta,
    ) -> Self {
        let dur = media.duration_sec.max(track_info.duration_sec).max(0.2);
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

        let has_separate_tracks = track_info.has_separate_tracks || sidecar.has_separate_tracks;
        let mut nle = if let Some(mut proj) = sidecar.project {
            if proj.bookmarks.is_empty() && !sidecar.bookmarks.is_empty() {
                proj.bookmarks = sidecar.bookmarks.clone();
            }
            proj
        } else {
            let mut proj = ClipNleProject::new_full(dur);
            proj.bookmarks = sidecar.bookmarks.clone();
            proj
        };
        nle.sanitize(dur);

        let preview_audio_48k = media.audio_samples_48k.clone();
        let waveform_peaks = if preview_audio_48k.is_empty() {
            Vec::new()
        } else {
            compute_waveform_peaks(&preview_audio_48k)
        };

        let mut st = Self {
            media,
            nle,
            nle_undo: Vec::new(),
            selected_seg: 0,
            has_separate_tracks,
            track_info,
            audio_mix_dirty: false,
            start_sec: 0.0,
            end_sec: dur,
            playhead_sec: 0.0,
            is_playing: false,
            show_share_modal: false,
            selected_tier: DiscordTier::Free10Mb,
            preview_tex,
            filmstrip_tex,
            waveform_peaks,
            preview_audio_48k,
            audio_mix_dirty_since: None,
            audio_mix_rendering: false,
            sidecar_game_name: sidecar.game_name,
            drag: TimelineDrag::None,
            last_seek_sent: -1.0,
        };
        st.sync_bounds_from_nle();
        st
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

    pub fn update_preview_audio(&mut self, samples: Vec<f32>) {
        self.waveform_peaks = if samples.is_empty() {
            Vec::new()
        } else {
            compute_waveform_peaks(&samples)
        };
        self.preview_audio_48k = Arc::new(samples);
        self.audio_mix_rendering = false;
    }

    pub fn push_undo_snapshot(&mut self, snapshot: ClipNleProject) {
        if self.nle_undo.len() >= MAX_UNDO_HISTORY {
            self.nle_undo.remove(0);
        }
        self.nle_undo.push(snapshot);
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.nle_undo.pop() else {
            return false;
        };
        let mix_changed = prev.audio_mix != self.nle.audio_mix;
        self.nle = prev;
        self.selected_seg = self
            .selected_seg
            .min(self.nle.segments.len().saturating_sub(1));
        self.sync_bounds_from_nle();
        if mix_changed {
            self.mark_audio_mix_dirty();
        }
        true
    }

    pub fn mark_audio_mix_dirty(&mut self) {
        self.audio_mix_dirty = true;
        self.audio_mix_dirty_since = Some(Instant::now());
    }

    pub fn segment_at_time(&self, t: f32) -> Option<usize> {
        self.nle
            .segments
            .iter()
            .position(|s| t >= s.start_sec && t <= s.end_sec)
            .or_else(|| {
                if self.nle.segments.is_empty() {
                    None
                } else {
                    Some(self.nle.segments.len() - 1)
                }
            })
    }

    pub fn sync_bounds_from_nle(&mut self) {
        let dur = self.media.duration_sec.max(0.2);
        let kept = self.nle.kept_segments();
        if let (Some(first), Some(last)) = (kept.first(), kept.last()) {
            self.start_sec = first.start_sec.clamp(0.0, dur);
            self.end_sec = last.end_sec.clamp(self.start_sec + 0.05, dur);
        } else {
            self.start_sec = 0.0;
            self.end_sec = dur;
        }
    }

    pub fn build_sidecar(&self) -> ClipSidecarMeta {
        ClipSidecarMeta {
            game_name: self.sidecar_game_name.clone(),
            has_separate_tracks: self.has_separate_tracks,
            bookmarks: self.nle.bookmarks.clone(),
            project: Some(self.nle.clone()),
        }
    }
}

/// Computes the 9:16 vertical crop rectangle inside a preview `stage_rect` for a given
/// horizontal pan offset `crop_x_offset` in `[-1.0, 1.0]` (`-1.0` = far left, `0.0` = centered,
/// `+1.0` = far right).
pub fn compute_9x16_crop_rect(stage_rect: Rect, crop_x_offset: f32) -> Rect {
    let stage_w = stage_rect.width().max(0.0);
    let stage_h = stage_rect.height().max(0.0);
    let crop_w = (stage_h * (9.0 / 16.0)).min(stage_w);
    let max_pan = ((stage_w - crop_w) * 0.5).max(0.0);
    let pan = if crop_x_offset.is_finite() {
        crop_x_offset.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let center_x = stage_rect.center().x + pan * max_pan;
    let min_x = (center_x - crop_w * 0.5).clamp(stage_rect.min.x, stage_rect.max.x - crop_w);
    Rect::from_min_size(pos2(min_x, stage_rect.min.y), vec2(crop_w, stage_h))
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
    pub show_settings: bool,
    pub redetect_wait_gen: Option<u64>,
    pub busy: bool,
    pub status_msg: String,
    pub error_msg: String,
    pub confirm_delete_path: Option<String>,
    pub selected_game_filter: Option<String>,
    pub search_query: String,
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

fn aspect_mode_label(mode: ClipAspectMode) -> &'static str {
    match mode {
        ClipAspectMode::Original => "16:9 Original",
        ClipAspectMode::Vertical9x16Blur => "9:16 Blurred BG",
        ClipAspectMode::Vertical9x16Crop => "9:16 Crop",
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
    if st.show_settings {
        if !modals_open
            && !ui.ctx().wants_keyboard_input()
            && ui.input(|i| i.key_pressed(egui::Key::Escape))
        {
            st.show_settings = false;
        } else {
            return show_clips_settings_page(ui, st, cfg, rt, tools);
        }
    }
    render_clips_gallery_view(ui, st, cfg, rt, tools)
}

// ============================================================================
// 1. Mini-NLE Clip Video Editor View
// ============================================================================

fn perform_split_at_playhead(ed: &mut ClipEditorState) {
    let snap = ed.nle.clone();
    if ed.nle.split_at(ed.playhead_sec) {
        ed.push_undo_snapshot(snap);
        // Select the right half created by the split
        if let Some(right_idx) = ed
            .nle
            .segments
            .iter()
            .position(|s| (s.start_sec - ed.playhead_sec).abs() < 0.02)
        {
            ed.selected_seg = right_idx;
        }
        ed.sync_bounds_from_nle();
    }
}

fn perform_toggle_segment(ed: &mut ClipEditorState, seg_idx: usize) {
    let snap = ed.nle.clone();
    if ed.nle.toggle_segment_enabled(seg_idx) {
        ed.push_undo_snapshot(snap);
        ed.sync_bounds_from_nle();
    }
}

fn perform_add_bookmark_at_playhead(ed: &mut ClipEditorState) {
    let dur = ed.media.duration_sec.max(0.2);
    let snap = ed.nle.clone();
    let label = format!("Highlight {}", ed.nle.bookmarks.len() + 1);
    ed.nle.bookmarks.push(ClipBookmark {
        time_sec: ed.playhead_sec.clamp(0.0, dur),
        label,
    });
    ed.nle.sanitize(dur);
    ed.push_undo_snapshot(snap);
}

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

    let dur = ed.media.duration_sec.max(0.2);
    if !ed.nle.segments.is_empty() {
        ed.selected_seg = ed.selected_seg.min(ed.nle.segments.len() - 1);
    } else {
        ed.selected_seg = 0;
    }

    // Keyboard shortcuts when no modal or text input has keyboard focus
    let shortcuts_enabled =
        !ed.show_share_modal && !modals_open && !ui.ctx().wants_keyboard_input();
    if shortcuts_enabled {
        let (space, split_s, cut_del, mark_b, undo_z) = ui.input(|i| {
            let no_mod = !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.command;
            (
                i.key_pressed(egui::Key::Space),
                no_mod && i.key_pressed(egui::Key::S),
                no_mod && (i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace)),
                no_mod && i.key_pressed(egui::Key::B),
                (i.modifiers.ctrl || i.modifiers.command) && i.key_pressed(egui::Key::Z),
            )
        });
        if space {
            events.push(ClipsEvent::EditorPlayToggle);
        }
        if split_s {
            perform_split_at_playhead(ed);
        }
        if cut_del {
            let idx = ed.selected_seg;
            perform_toggle_segment(ed, idx);
        }
        if mark_b {
            perform_add_bookmark_at_playhead(ed);
        }
        if undo_z {
            ed.undo();
        }
    }

    // Debounced (~120 ms) Game/Mic preview audio re-render
    if ed.audio_mix_dirty {
        let elapsed_ok = ed
            .audio_mix_dirty_since
            .map(|t| t.elapsed() >= Duration::from_millis(AUDIO_MIX_DEBOUNCE_MS))
            .unwrap_or(true);
        let pointer_down = ui.input(|i| i.pointer.any_down());
        if elapsed_ok && !pointer_down {
            ed.audio_mix_dirty = false;
            ed.audio_mix_dirty_since = None;
            ed.audio_mix_rendering = true;
            events.push(ClipsEvent::RenderPreviewAudio);
        }
    }

    // 1. Top Editor Bar
    apple_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            if ui
                .add(
                    egui::Button::new(RichText::new("< Back to Clips").size(11.5))
                        .corner_radius(CornerRadius::same(7)),
                )
                .clicked()
            {
                events.push(ClipsEvent::CloseClipEditor);
            }

            ui.add_space(6.0);
            ui.label(
                RichText::new(truncate_end(&ed.media.name, 34))
                    .strong()
                    .size(13.0)
                    .color(TEXT_PRIMARY),
            );
            let res_suffix = if ed.track_info.width > 0 && ed.track_info.height > 0 {
                format!(" · {}×{}", ed.track_info.width, ed.track_info.height)
            } else {
                String::new()
            };
            ui.label(
                RichText::new(format!(
                    "· {} · {}{res_suffix}",
                    format_timecode(dur),
                    format_size(ed.media.size_bytes)
                ))
                .size(11.0)
                .color(TEXT_MUTED),
            );

            // Track badge pill
            let (trk_txt, trk_col) = if ed.has_separate_tracks {
                ("2 Tracks (Game+Mic)", ACCENT_CYAN)
            } else {
                ("1 Track", TEXT_MUTED)
            };
            let trk_tip = if ed.track_info.audio_stream_count > 0 {
                format!(
                    "Detected {} audio stream(s) in source clip",
                    ed.track_info.audio_stream_count
                )
            } else {
                "Source clip audio track layout".to_string()
            };
            draw_inline_pill_resp(ui, trk_txt, trk_col).on_hover_text(trk_tip);

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let share_btn = egui::Button::new(
                    RichText::new("Share to Discord")
                        .strong()
                        .size(11.5)
                        .color(Color32::WHITE),
                )
                .fill(ACCENT_BLUE)
                .corner_radius(CornerRadius::same(8))
                .min_size(vec2(132.0, 27.0));

                if ui.add_enabled(!busy, share_btn).clicked() {
                    ed.show_share_modal = true;
                }

                let export_btn = egui::Button::new(
                    RichText::new("Export Edited MP4")
                        .strong()
                        .size(11.5)
                        .color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(28, 128, 86))
                .corner_radius(CornerRadius::same(8))
                .min_size(vec2(136.0, 27.0));

                if ui
                    .add_enabled(!busy, export_btn)
                    .on_hover_text(
                        "Export full-quality edited MP4 with all cuts, speed changes, 9:16 framing, fades & Game/Mic mix",
                    )
                    .clicked()
                {
                    events.push(ClipsEvent::ExportNle { tier: None });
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
            ui.add_space(5.0);
            if !error_msg.is_empty() {
                ui.label(RichText::new(&error_msg).size(11.0).color(DANGER_RED));
            } else {
                ui.label(RichText::new(&status_msg).size(11.0).color(if busy {
                    ACCENT_CYAN
                } else {
                    ACCENT_GREEN
                }));
            }
        }
    });

    ui.add_space(8.0);

    // 2. Center 16:9 Live Video Preview Stage (with 9:16 Live Crop Guide!)
    let avail = ui.available_size();
    let controls_reserve = 285.0;
    let max_h = (avail.y - controls_reserve).clamp(150.0, 360.0);
    let max_w = (avail.x - 16.0).max(280.0);
    let mut stage_w = max_w.min(max_h * 16.0 / 9.0);
    let mut stage_h = stage_w * 9.0 / 16.0;
    if stage_h > max_h {
        stage_h = max_h;
        stage_w = stage_h * 16.0 / 9.0;
    }

    let playhead_seg_idx = ed.segment_at_time(ed.playhead_sec);
    let playhead_in_cut = playhead_seg_idx
        .and_then(|i| ed.nle.segments.get(i))
        .map(|s| !s.enabled)
        .unwrap_or(false);

    ui.vertical_centered(|ui| {
        let (stage_r, stage_resp) = ui.allocate_exact_size(vec2(stage_w, stage_h), Sense::click());
        let p = ui.painter();
        p.rect_filled(
            stage_r,
            CornerRadius::same(12),
            Color32::from_rgb(10, 12, 16),
        );

        let mut drew_tex = false;
        let scrubbing = ed.drag != TimelineDrag::None;
        if scrubbing && !ed.filmstrip_tex.is_empty() {
            let frac = (ed.playhead_sec / dur).clamp(0.0, 1.0);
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
            let frac = (ed.playhead_sec / dur).clamp(0.0, 1.0);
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

        // Live 9:16 TikTok / Shorts / Reels Crop Guide Overlay
        if ed.nle.aspect_mode != ClipAspectMode::Original {
            let pan = if ed.nle.aspect_mode == ClipAspectMode::Vertical9x16Crop {
                ed.nle.crop_x_offset
            } else {
                0.0
            };
            let crop_r = compute_9x16_crop_rect(stage_r, pan);
            let pillar_alpha = if ed.nle.aspect_mode == ClipAspectMode::Vertical9x16Crop {
                172
            } else {
                136
            };
            let pillar_dim = Color32::from_rgba_unmultiplied(6, 8, 12, pillar_alpha);
            if crop_r.min.x > stage_r.min.x + 0.5 {
                p.rect_filled(
                    Rect::from_min_max(stage_r.min, pos2(crop_r.min.x, stage_r.max.y)),
                    CornerRadius::ZERO,
                    pillar_dim,
                );
            }
            if crop_r.max.x < stage_r.max.x - 0.5 {
                p.rect_filled(
                    Rect::from_min_max(pos2(crop_r.max.x, stage_r.min.y), stage_r.max),
                    CornerRadius::ZERO,
                    pillar_dim,
                );
            }
            // Dashed vibrant teal/cyan 9:16 framing guide
            draw_dashed_rect(p, crop_r, 6.0, 4.0, Stroke::new(1.8_f32, ACCENT_CYAN));

            // For Blurred BG mode, show subtle horizontal safe-zone lines where 16:9 gameplay sits
            if ed.nle.aspect_mode == ClipAspectMode::Vertical9x16Blur {
                let inner_h = crop_r.width() * 9.0 / 16.0;
                let cy = crop_r.center().y;
                let y_top = cy - inner_h * 0.5;
                let y_bot = cy + inner_h * 0.5;
                let guide_stroke =
                    Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(100, 210, 255, 130));
                draw_dashed_line(
                    p,
                    pos2(crop_r.min.x + 2.0, y_top),
                    pos2(crop_r.max.x - 2.0, y_top),
                    4.0,
                    4.0,
                    guide_stroke,
                );
                draw_dashed_line(
                    p,
                    pos2(crop_r.min.x + 2.0, y_bot),
                    pos2(crop_r.max.x - 2.0, y_bot),
                    4.0,
                    4.0,
                    guide_stroke,
                );
            }

            let guide_label = match ed.nle.aspect_mode {
                ClipAspectMode::Vertical9x16Blur => "9:16 Blurred BG".to_string(),
                ClipAspectMode::Vertical9x16Crop => {
                    let pct = (ed.nle.crop_x_offset * 100.0).round() as i32;
                    if pct == 0 {
                        "9:16 Crop · Center".to_string()
                    } else {
                        format!("9:16 Crop · Pan {pct:+}%")
                    }
                }
                ClipAspectMode::Original => String::new(),
            };
            draw_thumb_pill(
                p,
                pos2(crop_r.min.x + 6.0, crop_r.min.y + 6.0),
                &guide_label,
                ACCENT_CYAN,
            );
        }

        // Red dim tint & banner if playhead is currently parked inside a CUT segment
        if playhead_in_cut {
            p.rect_filled(
                stage_r,
                CornerRadius::same(12),
                Color32::from_rgba_unmultiplied(180, 28, 28, 42),
            );
            draw_thumb_pill(
                p,
                pos2(stage_r.max.x - 94.0, stage_r.min.y + 8.0),
                "CUT SEGMENT",
                DANGER_RED,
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
                26.0,
                Color32::from_rgba_unmultiplied(0, 0, 0, 155),
            );
            let c = stage_r.center();
            p.add(egui::Shape::convex_polygon(
                vec![
                    pos2(c.x - 7.0, c.y - 10.0),
                    pos2(c.x - 7.0, c.y + 10.0),
                    pos2(c.x + 11.0, c.y),
                ],
                Color32::WHITE,
                Stroke::NONE,
            ));
        }

        // Bottom-left active segment pill
        if let Some(si) = playhead_seg_idx {
            if let Some(seg) = ed.nle.segments.get(si) {
                let seg_lbl = if !seg.enabled {
                    format!("Seg {} · CUT", si + 1)
                } else if (seg.speed - 1.0).abs() > 0.01 {
                    format!("Seg {} · {:.2}×", si + 1, seg.speed)
                } else {
                    format!("Seg {}", si + 1)
                };
                draw_thumb_pill(
                    p,
                    pos2(stage_r.min.x + 8.0, stage_r.max.y - 24.0),
                    &seg_lbl,
                    if seg.enabled { ACCENT_CYAN } else { DANGER_RED },
                );
            }
        }

        // Bottom-right live timecode pill
        let tc = format!(
            "{} / {}",
            format_timecode(ed.playhead_sec),
            format_timecode(dur)
        );
        draw_thumb_pill(
            p,
            pos2(stage_r.max.x - 96.0, stage_r.max.y - 24.0),
            &tc,
            Color32::WHITE,
        );

        if stage_resp.clicked() {
            events.push(ClipsEvent::EditorPlayToggle);
        }
    });

    ui.add_space(8.0);

    // 3. NLE Editing Toolbar & Multi-Segment Interactive Timeline Card
    apple_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());

        let kept_count = ed.nle.segments.iter().filter(|s| s.enabled).count();
        let cut_count = ed.nle.segments.len().saturating_sub(kept_count);
        let out_dur = ed.nle.output_duration_sec();
        let selected_enabled = ed
            .nle
            .segments
            .get(ed.selected_seg)
            .map(|s| s.enabled)
            .unwrap_or(true);
        let can_cut_selected = !selected_enabled || kept_count > 1;
        let selected_speed = ed
            .nle
            .segments
            .get(ed.selected_seg)
            .map(|s| s.speed)
            .unwrap_or(1.0);

        // NLE Editing Toolbar Row
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.spacing_mut().item_spacing.y = 4.0;

            // Play / Pause button
            let play_btn = egui::Button::new(
                RichText::new(if ed.is_playing { "Pause" } else { "Play" })
                    .strong()
                    .size(11.2)
                    .color(Color32::WHITE),
            )
            .fill(if ed.is_playing {
                ACCENT_AMBER
            } else {
                ACCENT_BLUE
            })
            .corner_radius(CornerRadius::same(7))
            .min_size(vec2(64.0, 25.0));
            if ui
                .add(play_btn)
                .on_hover_text("Play / Pause edited montage (Space) — automatically skips CUT segments")
                .clicked()
            {
                events.push(ClipsEvent::EditorPlayToggle);
            }

            // Split (S)
            if ui
                .add(
                    egui::Button::new(
                        RichText::new("✂ Split (S)").size(11.0).color(TEXT_PRIMARY),
                    )
                    .corner_radius(CornerRadius::same(7))
                    .min_size(vec2(78.0, 25.0)),
                )
                .on_hover_text("Split the timeline at the current playhead position (Shortcut: S)")
                .clicked()
            {
                perform_split_at_playhead(ed);
            }

            // Cut / Restore Segment (Del)
            let (cut_label, cut_fill) = if selected_enabled {
                ("✕ Cut Seg (Del)", Color32::from_rgb(138, 36, 36))
            } else {
                ("✓ Restore (Del)", Color32::from_rgb(28, 118, 72))
            };
            let cut_btn = egui::Button::new(
                RichText::new(cut_label).size(11.0).color(if can_cut_selected {
                    Color32::WHITE
                } else {
                    TEXT_MUTED
                }),
            )
            .fill(if can_cut_selected { cut_fill } else { BG_WELL })
            .corner_radius(CornerRadius::same(7))
            .min_size(vec2(104.0, 25.0));
            if ui
                .add_enabled(can_cut_selected, cut_btn)
                .on_hover_text(if can_cut_selected {
                    "Cut or restore the selected segment (Shortcut: Delete / Backspace, or right-click any segment)"
                } else {
                    "Split the timeline first — at least one kept segment must remain"
                })
                .clicked()
            {
                let idx = ed.selected_seg;
                perform_toggle_segment(ed, idx);
            }

            // Add Bookmark (B)
            if ui
                .add(
                    egui::Button::new(
                        RichText::new("★ Mark (B)").size(11.0).color(ACCENT_AMBER),
                    )
                    .corner_radius(CornerRadius::same(7))
                    .min_size(vec2(76.0, 25.0)),
                )
                .on_hover_text("Drop a clickable highlight bookmark at the playhead (Shortcut: B)")
                .clicked()
            {
                perform_add_bookmark_at_playhead(ed);
            }

            // Undo (Ctrl+Z)
            let can_undo = !ed.nle_undo.is_empty();
            if ui
                .add_enabled(
                    can_undo,
                    egui::Button::new(RichText::new("↶ Undo").size(11.0))
                        .corner_radius(CornerRadius::same(7))
                        .min_size(vec2(58.0, 25.0)),
                )
                .on_hover_text("Undo last timeline edit (Shortcut: Ctrl+Z)")
                .clicked()
            {
                ed.undo();
            }

            // Reset Edits
            if ui
                .add(
                    egui::Button::new(RichText::new("Reset Edits").size(10.8))
                        .corner_radius(CornerRadius::same(7))
                        .min_size(vec2(72.0, 25.0)),
                )
                .on_hover_text("Restore full uncut timeline, 1.0× speed, original aspect, and default audio mix")
                .clicked()
            {
                let snap = ed.nle.clone();
                let bms = ed.nle.bookmarks.clone();
                let mix_changed = ed.nle.audio_mix != Default::default();
                ed.push_undo_snapshot(snap);
                ed.nle = ClipNleProject::new_full(dur);
                ed.nle.bookmarks = bms;
                ed.nle.sanitize(dur);
                ed.selected_seg = 0;
                ed.playhead_sec = 0.0;
                ed.sync_bounds_from_nle();
                if mix_changed {
                    ed.mark_audio_mix_dirty();
                }
                events.push(ClipsEvent::EditorSeek(0.0));
            }

            ui.add_space(4.0);

            // Selected Segment Speed pills
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                ui.label(RichText::new("Speed").size(10.8).color(TEXT_SECONDARY));
                egui::Frame::new()
                    .fill(BG_WELL)
                    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                    .corner_radius(CornerRadius::same(7))
                    .inner_margin(egui::Margin::same(2))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        for (spd, lbl) in [
                            (0.5_f32, "0.5×"),
                            (0.75_f32, "0.75×"),
                            (1.0_f32, "1.0×"),
                            (1.5_f32, "1.5×"),
                            (2.0_f32, "2.0×"),
                        ] {
                            let active = (selected_speed - spd).abs() < 0.03;
                            let btn = egui::Button::new(
                                RichText::new(lbl).size(10.4).color(if active {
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
                            if ui.add(btn).clicked() && !active {
                                let snap = ed.nle.clone();
                                ed.push_undo_snapshot(snap);
                                ed.nle.set_segment_speed(ed.selected_seg, spd);
                            }
                        }
                    });
            });

            // Right-aligned Output Duration Summary
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let summary = format!(
                    "Final: {:.1}s  ({} kept / {} cut)",
                    out_dur, kept_count, cut_count
                );
                ui.label(RichText::new(summary).strong().size(11.3).color(ACCENT_CYAN));
            });
        });

        ui.add_space(6.0);

        // Multi-Segment Interactive Filmstrip + Waveform + Bookmark Pin Timeline
        let tl_w = ui.available_width().max(260.0);
        let pin_lane_h = 18.0;
        let film_h = 66.0;
        let total_tl_h = pin_lane_h + film_h;

        let (full_r, _) = ui.allocate_exact_size(vec2(tl_w, total_tl_h), Sense::hover());
        let pin_lane_r =
            Rect::from_min_max(full_r.min, pos2(full_r.max.x, full_r.min.y + pin_lane_h));
        let film_r = Rect::from_min_max(pos2(full_r.min.x, pin_lane_r.max.y), full_r.max);

        // Interactable filmstrip area (click/drag scrub + right-click toggle segment)
        let tl_resp = ui.interact(
            film_r,
            Id::new("nle_timeline_filmstrip"),
            Sense::click_and_drag(),
        );

        let p = ui.painter();

        // Bookmark Pin Lane background
        p.rect_filled(pin_lane_r, CornerRadius::same(4), BG_HEADER);

        // Filmstrip well background
        p.rect_filled(film_r, CornerRadius::same(8), BG_WELL);

        // Draw filmstrip tiles edge-to-edge
        if !ed.filmstrip_tex.is_empty() {
            let n = ed.filmstrip_tex.len();
            let tile_w = film_r.width() / n as f32;
            for (i, tex) in ed.filmstrip_tex.iter().enumerate() {
                let x0 = film_r.min.x + i as f32 * tile_w;
                let tile_r =
                    Rect::from_min_max(pos2(x0, film_r.min.y), pos2(x0 + tile_w, film_r.max.y));
                p.image(
                    tex.id(),
                    tile_r,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
        }

        // Subtle dark scrim + live audio waveform bars across the bottom of the filmstrip
        if !ed.waveform_peaks.is_empty() {
            let wave_band = Rect::from_min_max(
                pos2(film_r.min.x, film_r.max.y - 26.0),
                film_r.max,
            );
            p.rect_filled(
                wave_band,
                CornerRadius::ZERO,
                Color32::from_rgba_unmultiplied(8, 10, 14, 115),
            );
            let bars = ed.waveform_peaks.len();
            let step = film_r.width() / bars as f32;
            for (i, &pk) in ed.waveform_peaks.iter().enumerate() {
                let h = (pk.clamp(0.0, 1.0) * 22.0).max(1.5);
                let x = film_r.min.x + (i as f32 + 0.5) * step;
                p.line_segment(
                    [pos2(x, film_r.max.y - 2.0), pos2(x, film_r.max.y - 2.0 - h)],
                    Stroke::new(
                        (step * 0.72).clamp(1.0, 2.5),
                        Color32::from_rgba_unmultiplied(100, 210, 255, 165),
                    ),
                );
            }
        }

        // Paint every NLE Segment on the filmstrip
        for (idx, seg) in ed.nle.segments.iter().enumerate() {
            let x0 = film_r.min.x + (seg.start_sec / dur).clamp(0.0, 1.0) * film_r.width();
            let x1 = film_r.min.x + (seg.end_sec / dur).clamp(0.0, 1.0) * film_r.width();
            let seg_r = Rect::from_min_max(pos2(x0, film_r.min.y), pos2(x1, film_r.max.y));
            let selected = idx == ed.selected_seg;

            if seg.enabled {
                if selected {
                    p.rect_filled(
                        seg_r,
                        CornerRadius::same(3),
                        Color32::from_rgba_unmultiplied(100, 210, 255, 34),
                    );
                }
                let border_col = if selected {
                    ACCENT_CYAN
                } else {
                    Color32::from_rgba_unmultiplied(48, 209, 88, 195)
                };
                p.rect_stroke(
                    seg_r,
                    CornerRadius::same(3),
                    Stroke::new(if selected { 2.4_f32 } else { 1.4_f32 }, border_col),
                    StrokeKind::Inside,
                );

                // Speed badge when != 1.0x
                if (seg.speed - 1.0).abs() > 0.01 && seg_r.width() >= 28.0 {
                    let spd_txt = format!("{:.2}×", seg.speed)
                        .replace(".00×", "×")
                        .replace("0×", "×");
                    let badge_r =
                        Rect::from_min_size(pos2(seg_r.min.x + 4.0, seg_r.min.y + 4.0), vec2(32.0, 15.0));
                    p.rect_filled(
                        badge_r,
                        CornerRadius::same(4),
                        Color32::from_rgba_unmultiplied(10, 132, 255, 225),
                    );
                    p.text(
                        badge_r.center(),
                        Align2::CENTER_CENTER,
                        spd_txt,
                        FontId::proportional(9.6),
                        Color32::WHITE,
                    );
                }
            } else {
                // Cut / Disabled segment: darkened red tint + diagonal cross-hatch + strikethrough!
                p.rect_filled(
                    seg_r,
                    CornerRadius::same(2),
                    Color32::from_rgba_unmultiplied(145, 22, 26, 155),
                );
                let clipped = p.with_clip_rect(seg_r);
                let hatch_col = Color32::from_rgba_unmultiplied(255, 95, 88, 110);
                let spacing = 12.0;
                let mut offset = -seg_r.height();
                while offset < seg_r.width() + seg_r.height() {
                    clipped.line_segment(
                        [
                            pos2(seg_r.min.x + offset, seg_r.min.y),
                            pos2(seg_r.min.x + offset + seg_r.height(), seg_r.max.y),
                        ],
                        Stroke::new(1.1_f32, hatch_col),
                    );
                    offset += spacing;
                }
                // Horizontal strikethrough line
                clipped.line_segment(
                    [
                        pos2(seg_r.min.x + 2.0, seg_r.center().y),
                        pos2(seg_r.max.x - 2.0, seg_r.center().y),
                    ],
                    Stroke::new(1.8_f32, DANGER_RED),
                );
                if seg_r.width() >= 34.0 {
                    let cut_tag = Rect::from_center_size(seg_r.center(), vec2(30.0, 15.0));
                    clipped.rect_filled(
                        cut_tag,
                        CornerRadius::same(4),
                        Color32::from_rgba_unmultiplied(20, 10, 12, 210),
                    );
                    clipped.text(
                        cut_tag.center(),
                        Align2::CENTER_CENTER,
                        "CUT",
                        FontId::proportional(9.5),
                        DANGER_RED,
                    );
                }
                p.rect_stroke(
                    seg_r,
                    CornerRadius::same(2),
                    Stroke::new(
                        if selected { 2.2_f32 } else { 1.2_f32 },
                        if selected {
                            Color32::from_rgb(255, 110, 96)
                        } else {
                            Color32::from_rgba_unmultiplied(255, 69, 58, 170)
                        },
                    ),
                    StrokeKind::Inside,
                );
            }

            // Crisp split divider line between adjacent segments
            if idx > 0 {
                p.line_segment(
                    [pos2(x0, film_r.min.y), pos2(x0, film_r.max.y)],
                    Stroke::new(1.6_f32, Color32::from_rgba_unmultiplied(245, 248, 255, 190)),
                );
            }
        }

        // Clickable ★ Bookmark Pins along the top lane (plus faint vertical guide lines)
        let mut clicked_bookmark_time: Option<f32> = None;
        for (bi, bm) in ed.nle.bookmarks.iter().enumerate() {
            let bx = film_r.min.x + (bm.time_sec / dur).clamp(0.0, 1.0) * film_r.width();
            let pin_r = Rect::from_center_size(
                pos2(bx.clamp(pin_lane_r.min.x + 8.0, pin_lane_r.max.x - 8.0), pin_lane_r.center().y),
                vec2(16.0, pin_lane_h),
            );
            let pin_resp = ui
                .interact(
                    pin_r,
                    Id::new(("nle_bm_pin", bi)),
                    Sense::click(),
                )
                .on_hover_text(format!(
                    "★ {} ({})\nClick to jump playhead here",
                    if bm.label.is_empty() {
                        "Highlight"
                    } else {
                        &bm.label
                    },
                    format_timecode(bm.time_sec)
                ));

            let p_bm = ui.painter();
            p_bm.line_segment(
                [pos2(bx, pin_lane_r.max.y), pos2(bx, film_r.max.y)],
                Stroke::new(
                    1.0_f32,
                    Color32::from_rgba_unmultiplied(255, 159, 10, if pin_resp.hovered() { 210 } else { 95 }),
                ),
            );
            if pin_resp.hovered() {
                p_bm.circle_filled(
                    pin_r.center(),
                    8.0,
                    Color32::from_rgba_unmultiplied(255, 159, 10, 55),
                );
            }
            p_bm.text(
                pin_r.center(),
                Align2::CENTER_CENTER,
                "★",
                FontId::proportional(12.0),
                if pin_resp.hovered() {
                    Color32::WHITE
                } else {
                    ACCENT_AMBER
                },
            );
            if pin_resp.clicked() {
                clicked_bookmark_time = Some(bm.time_sec);
            }
        }

        if let Some(bm_t) = clicked_bookmark_time {
            ed.playhead_sec = bm_t.clamp(0.0, dur);
            if let Some(si) = ed.segment_at_time(ed.playhead_sec) {
                ed.selected_seg = si;
            }
            ed.last_seek_sent = ed.playhead_sec;
            events.push(ClipsEvent::EditorSeek(ed.playhead_sec));
        }

        // Crisp white Playhead cursor line across pin lane + filmstrip
        let play_x = film_r.min.x + (ed.playhead_sec / dur).clamp(0.0, 1.0) * film_r.width();
        let p_ph = ui.painter();
        p_ph.line_segment(
            [pos2(play_x, pin_lane_r.min.y + 1.0), pos2(play_x, film_r.max.y + 2.0)],
            Stroke::new(2.2_f32, Color32::WHITE),
        );
        p_ph.add(egui::Shape::convex_polygon(
            vec![
                pos2(play_x - 5.0, pin_lane_r.min.y + 1.0),
                pos2(play_x + 5.0, pin_lane_r.min.y + 1.0),
                pos2(play_x, pin_lane_r.min.y + 7.5),
            ],
            Color32::WHITE,
            Stroke::NONE,
        ));

        // Pointer interaction on filmstrip: click selects segment & seeks, drag scrubs, right-click toggles Cut/Restore
        if tl_resp.secondary_clicked() {
            if let Some(pos) = tl_resp.interact_pointer_pos() {
                let t = (((pos.x - film_r.min.x) / film_r.width()).clamp(0.0, 1.0)) * dur;
                if let Some(si) = ed.segment_at_time(t) {
                    ed.selected_seg = si;
                    perform_toggle_segment(ed, si);
                }
            }
        } else if let Some(pos) = tl_resp.interact_pointer_pos() {
            let t = (((pos.x - film_r.min.x) / film_r.width()).clamp(0.0, 1.0)) * dur;
            if tl_resp.drag_started() || tl_resp.clicked() {
                ed.drag = TimelineDrag::Playhead;
            }
            if tl_resp.dragged() || tl_resp.clicked() {
                ed.playhead_sec = t;
                if let Some(si) = ed.segment_at_time(t) {
                    ed.selected_seg = si;
                }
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

    ui.add_space(8.0);

    // 4. Compact Pro Controls Strip: Separate Audio Track Mixer + 9:16 Aspect & Fades
    apple_card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        let avail_w = ui.available_width();
        let left_w = (avail_w * 0.48).clamp(240.0, 480.0);
        let right_w = (avail_w - left_w - 18.0).max(240.0);

        ui.horizontal_top(|ui| {
            // Left Column: Separate Audio Track Mixer (Game / Desktop + Microphone)
            ui.allocate_ui_with_layout(
                vec2(left_w, 0.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Audio Mix")
                                .strong()
                                .size(11.8)
                                .color(TEXT_PRIMARY),
                        );
                        if ed.has_separate_tracks {
                            draw_inline_pill(ui, "Game + Mic", ACCENT_GREEN);
                        } else {
                            let resp = draw_inline_pill_resp(ui, "Single Track", TEXT_MUTED);
                            resp.on_hover_text(
                                "This clip was recorded with a single mixed audio track. Enable 'Separate Audio Tracks (Game + Mic)' in Clips settings for independent mixing on new clips.",
                            );
                        }
                        if ed.audio_mix_rendering {
                            ui.label(
                                RichText::new("Updating mix...")
                                    .size(10.4)
                                    .color(ACCENT_CYAN),
                            );
                        }
                    });

                    ui.add_space(5.0);
                    let slider_w = (left_w - 148.0).clamp(72.0, 230.0);

                    // Row 1: Game / Desktop Track
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.allocate_ui(vec2(58.0, 22.0), |ui| {
                            ui.label(
                                RichText::new("Game / PC")
                                    .size(11.0)
                                    .color(if ed.nle.audio_mix.mute_game {
                                        TEXT_MUTED
                                    } else {
                                        TEXT_SECONDARY
                                    }),
                            );
                        });
                        let mute_g = egui::Button::new(
                            RichText::new("M").strong().size(10.5).color(
                                if ed.nle.audio_mix.mute_game {
                                    Color32::WHITE
                                } else {
                                    TEXT_SECONDARY
                                },
                            ),
                        )
                        .fill(if ed.nle.audio_mix.mute_game {
                            DANGER_RED
                        } else {
                            BG_WELL
                        })
                        .corner_radius(CornerRadius::same(5))
                        .min_size(vec2(22.0, 20.0));
                        if ui
                            .add(mute_g)
                            .on_hover_text("Mute / Unmute Game & Desktop audio track")
                            .clicked()
                        {
                            ed.nle.audio_mix.mute_game = !ed.nle.audio_mix.mute_game;
                            ed.mark_audio_mix_dirty();
                        }

                        let g_resp = apple_slider(
                            ui,
                            &mut ed.nle.audio_mix.game_volume,
                            0.0..=2.0,
                            ACCENT_GREEN,
                            !ed.nle.audio_mix.mute_game,
                            slider_w,
                        );
                        if g_resp.changed() {
                            ed.mark_audio_mix_dirty();
                        }
                        ui.label(
                            RichText::new(format!(
                                "{:.0}%",
                                ed.nle.audio_mix.game_volume * 100.0
                            ))
                            .size(10.8)
                            .color(TEXT_SECONDARY),
                        );
                    });

                    ui.add_space(3.0);

                    // Row 2: Microphone Track
                    let mic_enabled = ed.has_separate_tracks;
                    let mic_row = ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.allocate_ui(vec2(58.0, 22.0), |ui| {
                            ui.label(
                                RichText::new("Mic")
                                    .size(11.0)
                                    .color(if !mic_enabled || ed.nle.audio_mix.mute_mic {
                                        TEXT_MUTED
                                    } else {
                                        TEXT_SECONDARY
                                    }),
                            );
                        });
                        let mute_m = egui::Button::new(
                            RichText::new("M").strong().size(10.5).color(
                                if mic_enabled && ed.nle.audio_mix.mute_mic {
                                    Color32::WHITE
                                } else {
                                    TEXT_MUTED
                                },
                            ),
                        )
                        .fill(if mic_enabled && ed.nle.audio_mix.mute_mic {
                            DANGER_RED
                        } else {
                            BG_WELL
                        })
                        .corner_radius(CornerRadius::same(5))
                        .min_size(vec2(22.0, 20.0));
                        if ui
                            .add_enabled(mic_enabled, mute_m)
                            .on_hover_text(if mic_enabled {
                                "Mute / Unmute Microphone audio track"
                            } else {
                                "Enable Separate Audio Tracks for new clips"
                            })
                            .clicked()
                        {
                            ed.nle.audio_mix.mute_mic = !ed.nle.audio_mix.mute_mic;
                            ed.mark_audio_mix_dirty();
                        }

                        let m_resp = apple_slider(
                            ui,
                            &mut ed.nle.audio_mix.mic_volume,
                            0.0..=2.0,
                            ACCENT_AMBER,
                            mic_enabled && !ed.nle.audio_mix.mute_mic,
                            slider_w,
                        );
                        if m_resp.changed() {
                            ed.mark_audio_mix_dirty();
                        }
                        if !mic_enabled {
                            m_resp.on_hover_text("Enable Separate Audio Tracks for new clips");
                        }
                        ui.label(
                            RichText::new(format!(
                                "{:.0}%",
                                ed.nle.audio_mix.mic_volume * 100.0
                            ))
                            .size(10.8)
                            .color(if mic_enabled {
                                TEXT_SECONDARY
                            } else {
                                TEXT_MUTED
                            }),
                        );
                    });
                    if !mic_enabled {
                        mic_row
                            .response
                            .on_hover_text("Enable Separate Audio Tracks for new clips");
                    }
                },
            );

            ui.separator();

            // Right Column: 9:16 Aspect Ratio Selector + Pan X + Audio/Video Fades
            ui.allocate_ui_with_layout(
                vec2(right_w, 0.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(
                            RichText::new("Framing")
                                .strong()
                                .size(11.8)
                                .color(TEXT_PRIMARY),
                        );

                        egui::Frame::new()
                            .fill(BG_WELL)
                            .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                            .corner_radius(CornerRadius::same(7))
                            .inner_margin(egui::Margin::same(2))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                for mode in [
                                    ClipAspectMode::Original,
                                    ClipAspectMode::Vertical9x16Blur,
                                    ClipAspectMode::Vertical9x16Crop,
                                ] {
                                    let active = ed.nle.aspect_mode == mode;
                                    let btn = egui::Button::new(
                                        RichText::new(aspect_mode_label(mode)).size(10.6).color(
                                            if active { Color32::WHITE } else { TEXT_SECONDARY },
                                        ),
                                    )
                                    .fill(if active {
                                        ACCENT_BLUE
                                    } else {
                                        Color32::TRANSPARENT
                                    })
                                    .stroke(Stroke::NONE)
                                    .corner_radius(CornerRadius::same(5));
                                    if ui.add(btn).clicked() && !active {
                                        let snap = ed.nle.clone();
                                        ed.push_undo_snapshot(snap);
                                        ed.nle.aspect_mode = mode;
                                    }
                                }
                            });
                    });

                    if ed.nle.aspect_mode == ClipAspectMode::Vertical9x16Crop {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(RichText::new("Pan X").size(10.8).color(TEXT_SECONDARY));
                            let pan_w = (right_w - 140.0).clamp(70.0, 210.0);
                            apple_slider(
                                ui,
                                &mut ed.nle.crop_x_offset,
                                -1.0..=1.0,
                                ACCENT_CYAN,
                                true,
                                pan_w,
                            );
                            let pct = (ed.nle.crop_x_offset * 100.0).round() as i32;
                            ui.label(
                                RichText::new(format!("{pct:+}%"))
                                    .size(10.6)
                                    .color(ACCENT_CYAN),
                            );
                            if pct != 0 && ui.small_button("Center").clicked() {
                                ed.nle.crop_x_offset = 0.0;
                            }
                        });
                    }

                    ui.add_space(5.0);

                    // Audio Fade In/Out + Video Fade In/Out (0.0s–2.0s)
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.spacing_mut().item_spacing.y = 4.0;

                        ui.label(RichText::new("Audio Fade").size(10.8).color(TEXT_SECONDARY));
                        ui.label(RichText::new("In").size(10.4).color(TEXT_MUTED));
                        let af_in = ui.add(
                            egui::DragValue::new(&mut ed.nle.audio_mix.fade_in_sec)
                                .range(0.0..=2.0)
                                .speed(0.05)
                                .fixed_decimals(1)
                                .suffix("s"),
                        );
                        ui.label(RichText::new("Out").size(10.4).color(TEXT_MUTED));
                        let af_out = ui.add(
                            egui::DragValue::new(&mut ed.nle.audio_mix.fade_out_sec)
                                .range(0.0..=2.0)
                                .speed(0.05)
                                .fixed_decimals(1)
                                .suffix("s"),
                        );
                        if af_in.changed() || af_out.changed() {
                            ed.mark_audio_mix_dirty();
                        }

                        ui.add_space(6.0);
                        ui.label(RichText::new("Video Fade").size(10.8).color(TEXT_SECONDARY));
                        ui.label(RichText::new("In").size(10.4).color(TEXT_MUTED));
                        ui.add(
                            egui::DragValue::new(&mut ed.nle.video_fade_in_sec)
                                .range(0.0..=2.0)
                                .speed(0.05)
                                .fixed_decimals(1)
                                .suffix("s"),
                        );
                        ui.label(RichText::new("Out").size(10.4).color(TEXT_MUTED));
                        ui.add(
                            egui::DragValue::new(&mut ed.nle.video_fade_out_sec)
                                .range(0.0..=2.0)
                                .speed(0.05)
                                .fixed_decimals(1)
                                .suffix("s"),
                        );
                    });
                },
            );
        });
    });

    // 5. Share / Export to Discord Compression Tier Modal (routes through NLE export!)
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
        let modal_w = (screen.width() - 48.0).clamp(350.0, 460.0);
        let modal_h = (screen.height() - 64.0).clamp(340.0, 420.0);
        let mut open = true;
        let out_dur = ed.nle.output_duration_sec().max(0.2);
        let kept_n = ed.nle.kept_segments().len();
        let aspect_txt = aspect_mode_label(ed.nle.aspect_mode);
        let win_resp = egui::Window::new("Share Edited Clip to Discord")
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
                        "Edited output: {:.1}s ({kept_n} seg) · {aspect_txt} · Includes cuts, speed, fades & audio mix",
                        out_dur
                    ))
                    .size(11.0)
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
                        ed.selected_tier.estimate_summary(out_dur)
                    ))
                    .size(11.0)
                    .color(ACCENT_CYAN),
                );

                ui.add_space(10.0);
                let go_btn = egui::Button::new(
                    RichText::new(if busy {
                        "Rendering & Compressing on GPU..."
                    } else {
                        "Export & Open Drag-Drop Window"
                    })
                    .strong()
                    .color(Color32::WHITE),
                )
                .fill(if busy { BG_WELL } else { ACCENT_BLUE })
                .corner_radius(CornerRadius::same(9))
                .min_size(vec2(ui.available_width(), 34.0));

                if ui.add_enabled(!busy, go_btn).clicked() {
                    events.push(ClipsEvent::ExportNle {
                        tier: Some(ed.selected_tier),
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
// 3. Dedicated Clips Settings Page & Shared Encoder Badge Helper
// ============================================================================

fn resolve_clips_folder_display(custom_dir: &str) -> String {
    if !custom_dir.trim().is_empty() {
        custom_dir.trim().to_string()
    } else if let Some(home) = std::env::var_os("USERPROFILE") {
        std::path::PathBuf::from(home)
            .join("Videos")
            .join("JIMPEE Clips")
            .to_string_lossy()
            .into_owned()
    } else {
        "clips".to_string()
    }
}

fn active_codec_display<'a>(cfg: &ClipsConfig, rt: &'a ClipsRuntimeState) -> &'a str {
    if !rt.codec_label.is_empty() {
        rt.codec_label.as_str()
    } else {
        match cfg.video_codec.as_str() {
            "hevc" => "HEVC",
            "av1" => "AV1",
            _ => "H.264",
        }
    }
}

fn draw_encoder_status_badge(
    ui: &mut Ui,
    cfg: &ClipsConfig,
    rt: &ClipsRuntimeState,
    scanning: bool,
) {
    let detecting =
        scanning || rt.encoder_label.is_empty() || rt.encoder_label == "Detecting GPU...";
    let codec_disp = active_codec_display(cfg, rt);
    let (badge_txt, enc_col, badge_tip) = if detecting {
        (
            "Scanning GPU...".to_string(),
            ACCENT_CYAN,
            "Probing available GPU hardware encoders (AMD AMF / NVIDIA NVENC / Intel QSV)..."
                .to_string(),
        )
    } else if rt.is_hardware_gpu && rt.is_zero_copy {
        let adapter_note = if rt.gpu_adapter_name.is_empty() {
            String::new()
        } else {
            format!("\nGPU Adapter: {}", rt.gpu_adapter_name)
        };
        (
            format!("{} · {} · Zero-Copy", rt.encoder_label, codec_disp),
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
            format!("{} · {} · Compat", rt.encoder_label, codec_disp),
            ACCENT_CYAN,
            format!(
                "Hardware GPU encoding ({}) in compatibility mode (automatic fallback when Zero-Copy D3D11 isn't supported by the active display/driver).{adapter_note}",
                rt.encoder_codec
            ),
        )
    } else {
        (
            format!("{} · {}", rt.encoder_label, codec_disp),
            ACCENT_AMBER,
            "Running on CPU software fallback. Update your GPU driver or click Re-detect GPU in Clips Settings to use hardware AMD AMF / NVIDIA NVENC / Intel QSV.".to_string(),
        )
    };

    egui::Frame::new()
        .fill(BG_WELL)
        .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                if detecting {
                    ui.add(egui::Spinner::new().size(11.0).color(ACCENT_CYAN));
                }
                ui.label(RichText::new(badge_txt).size(10.8).color(enc_col))
                    .on_hover_text(badge_tip);
            });
        });
}

fn show_clips_settings_page(
    ui: &mut Ui,
    st: &mut ClipsUiState,
    cfg: &mut ClipsConfig,
    rt: &ClipsRuntimeState,
    tools: &StudioToolsStatus,
) -> Vec<ClipsEvent> {
    let mut events = Vec::new();
    let detecting = rt.encoder_label.is_empty() || rt.encoder_label == "Detecting GPU...";
    let scanning = st.redetect_wait_gen.is_some() || detecting;

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // Top Settings Header Bar
            apple_card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("← Back to Clips")
                                    .size(11.5)
                                    .color(TEXT_PRIMARY),
                            )
                            .fill(BG_WELL)
                            .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(vec2(118.0, 28.0)),
                        )
                        .clicked()
                    {
                        st.show_settings = false;
                    }

                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("Clips Settings")
                            .strong()
                            .size(15.0)
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new("· Press Esc to return")
                            .size(11.0)
                            .color(TEXT_MUTED),
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        draw_encoder_status_badge(ui, cfg, rt, scanning);
                    });
                });
            });

            ui.add_space(12.0);

            // Card 1 — Capture & Video Quality
            apple_card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("Capture & Video Quality")
                        .strong()
                        .size(13.5)
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(
                        "Choose when Instant Replay is ready, how much it keeps, and how your clips look.",
                    )
                    .size(11.0)
                    .color(TEXT_MUTED),
                );
                ui.add_space(10.0);

                egui::Grid::new("clips_settings_capture_grid")
                    .num_columns(2)
                    .spacing([24.0, 10.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("Get Ready").size(11.8).color(TEXT_SECONDARY));
                        if draw_pill_selector(
                            ui,
                            &[
                                (ReplayMode::WhileGameOpen, "While a game is open"),
                                (ReplayMode::Always, "Always"),
                            ],
                            &mut cfg.replay_mode,
                        ) {
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: true,
                            });
                        }
                        ui.end_row();

                        ui.label(
                            RichText::new("Keep the Last Minute In")
                                .size(11.8)
                                .color(TEXT_SECONDARY),
                        );
                        ui.vertical(|ui| {
                            if draw_pill_selector(
                                ui,
                                &[
                                    (ReplayStorage::Memory, "Memory"),
                                    (ReplayStorage::Disk, "Disk"),
                                ],
                                &mut cfg.replay_storage,
                            ) {
                                events.push(ClipsEvent::ConfigChanged {
                                    restart_recorder: true,
                                });
                            }
                            let need = replay_estimate(cfg);
                            let note = match cfg.replay_storage {
                                ReplayStorage::Memory => format!(
                                    "Uses up to {} MB of memory. Nothing goes to the disk until you save a clip.",
                                    need.memory_mb
                                ),
                                ReplayStorage::Disk => format!(
                                    "Writes about {:.0} GB per hour to the disk while it is ready.",
                                    need.disk_gb_per_hour
                                ),
                            };
                            ui.add_space(2.0);
                            ui.label(RichText::new(note).size(10.5).color(TEXT_MUTED));
                        });
                        ui.end_row();

                        ui.label(
                            RichText::new("Buffer Duration")
                                .size(11.8)
                                .color(TEXT_SECONDARY),
                        );
                        if draw_pill_selector(
                            ui,
                            &[(15, "15s"), (30, "30s"), (60, "60s"), (120, "2m")],
                            &mut cfg.buffer_seconds,
                        ) {
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: true,
                            });
                        }
                        ui.end_row();

                        ui.label(RichText::new("Resolution").size(11.8).color(TEXT_SECONDARY));
                        if draw_pill_selector(
                            ui,
                            &[(0, "Native"), (1080, "1080p"), (720, "720p")],
                            &mut cfg.max_height,
                        ) {
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: true,
                            });
                        }
                        ui.end_row();

                        ui.label(RichText::new("Frame Rate").size(11.8).color(TEXT_SECONDARY));
                        if draw_pill_selector(
                            ui,
                            &[(60, "60 FPS"), (30, "30 FPS")],
                            &mut cfg.fps,
                        ) {
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: true,
                            });
                        }
                        ui.end_row();

                        ui.label(RichText::new("Quality").size(11.8).color(TEXT_SECONDARY));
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
                        ui.end_row();
                    });
            });

            ui.add_space(12.0);

            // Card 2 — Hardware GPU & Codec
            apple_card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("Hardware GPU & Codec")
                        .strong()
                        .size(13.5)
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(
                        "Hardware encoding keeps gameplay FPS untouched. HEVC & AV1 automatically fall back to H.264 if your GPU does not support them.",
                    )
                    .size(11.0)
                    .color(TEXT_MUTED),
                );
                ui.add_space(10.0);

                egui::Grid::new("clips_settings_gpu_grid")
                    .num_columns(2)
                    .spacing([24.0, 10.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("Video Codec").size(11.8).color(TEXT_SECONDARY));
                        ui.vertical(|ui| {
                            let mut codec_idx = match cfg.video_codec.as_str() {
                                "hevc" => 1u32,
                                "av1" => 2u32,
                                _ => 0u32,
                            };
                            if draw_pill_selector(
                                ui,
                                &[(0, "H.264"), (1, "HEVC (H.265)"), (2, "AV1")],
                                &mut codec_idx,
                            ) {
                                cfg.video_codec = match codec_idx {
                                    1 => "hevc".into(),
                                    2 => "av1".into(),
                                    _ => "h264".into(),
                                };
                                events.push(ClipsEvent::ConfigChanged {
                                    restart_recorder: true,
                                });
                            }
                            ui.add_space(2.0);
                            ui.label(
                                RichText::new(
                                    "Auto-fallback order: AV1 → HEVC → H.264 → CPU x264.",
                                )
                                .size(10.5)
                                .color(TEXT_MUTED),
                            );
                        });
                        ui.end_row();

                        ui.label(
                            RichText::new("Hardware Encoder")
                                .size(11.8)
                                .color(TEXT_SECONDARY),
                        );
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
                        ui.end_row();
                    });

                ui.add_space(10.0);

                // Active GPU Adapter & Pipeline Readout
                let adapter_disp = if rt.gpu_adapter_name.is_empty() {
                    "Default Display Adapter"
                } else {
                    rt.gpu_adapter_name.as_str()
                };
                let pipeline_disp = if scanning {
                    "Detecting..."
                } else if rt.is_hardware_gpu && rt.is_zero_copy {
                    "Zero-Copy D3D11"
                } else if rt.is_hardware_gpu {
                    "Hardware Compat"
                } else if rt.encoder_label == "FFmpeg not installed" {
                    "FFmpeg Missing"
                } else {
                    "CPU Software"
                };

                egui::Frame::new()
                    .fill(BG_WELL)
                    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("GPU:").size(11.2).color(TEXT_MUTED));
                            ui.label(
                                RichText::new(adapter_disp)
                                    .size(11.2)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(RichText::new("·").size(11.2).color(TEXT_MUTED));
                            ui.label(RichText::new("Pipeline:").size(11.2).color(TEXT_MUTED));
                            let pipe_col = if scanning {
                                ACCENT_CYAN
                            } else if rt.is_hardware_gpu && rt.is_zero_copy {
                                ACCENT_GREEN
                            } else if rt.is_hardware_gpu {
                                ACCENT_CYAN
                            } else {
                                ACCENT_AMBER
                            };
                            ui.label(
                                RichText::new(pipeline_disp)
                                    .size(11.2)
                                    .strong()
                                    .color(pipe_col),
                            );
                        });
                    });

                ui.add_space(10.0);

                // Re-detect GPU Button + Live Spinner + Result Message
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    if scanning {
                        ui.add(egui::Spinner::new().size(15.0).color(ACCENT_CYAN));
                    }
                    let redetect_btn = egui::Button::new(
                        RichText::new(if scanning {
                            "Scanning GPU..."
                        } else {
                            "Re-detect GPU"
                        })
                        .size(11.4)
                        .strong()
                        .color(if scanning {
                            TEXT_MUTED
                        } else {
                            Color32::WHITE
                        }),
                    )
                    .fill(if scanning { BG_WELL } else { ACCENT_BLUE })
                    .corner_radius(CornerRadius::same(8))
                    .min_size(vec2(126.0, 28.0));

                    if ui
                        .add_enabled(!scanning, redetect_btn)
                        .on_hover_text(
                            "Re-probe GPU hardware encoders (AMD AMF / NVIDIA NVENC / Intel QSV) with a 4s per-probe safety timeout",
                        )
                        .clicked()
                    {
                        events.push(ClipsEvent::RedetectGpu);
                    }

                    if !tools.ready() {
                        let install_btn = egui::Button::new(
                            RichText::new("Install FFmpeg (Portable)")
                                .size(11.2)
                                .color(Color32::WHITE),
                        )
                        .fill(ACCENT_BLUE)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(vec2(156.0, 28.0));
                        if ui.add_enabled(!st.busy, install_btn).clicked() {
                            events.push(ClipsEvent::InstallTools);
                        }
                    }

                    let is_hotkey_status = st.status_msg.contains("hotkey");
                    if !st.status_msg.is_empty() && st.error_msg.is_empty() && !is_hotkey_status {
                        ui.label(
                            RichText::new(&st.status_msg)
                                .size(11.2)
                                .color(if scanning || st.busy {
                                    ACCENT_CYAN
                                } else {
                                    ACCENT_GREEN
                                }),
                        );
                    } else if !rt.last_error.is_empty() {
                        ui.label(RichText::new(&rt.last_error).size(11.2).color(ACCENT_AMBER));
                    } else if !detecting {
                        let codec_disp = active_codec_display(cfg, rt);
                        ui.label(
                            RichText::new(format!(
                                "Active: {} · {}",
                                rt.encoder_label, codec_disp
                            ))
                            .size(11.2)
                            .color(TEXT_SECONDARY),
                        );
                    }
                });
            });

            ui.add_space(12.0);

            // Card 3 — Audio, Game Detection & Overlay
            apple_card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("Audio, Game Detection & Overlay")
                        .strong()
                        .size(13.5)
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(
                        "Choose which audio streams to include in clips and how Instant Replay behaves while gaming.",
                    )
                    .size(11.0)
                    .color(TEXT_MUTED),
                );
                ui.add_space(10.0);

                ui.columns(2, |cols| {
                    cols[0].vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 7.0;
                        ui.label(
                            RichText::new("Audio Capture")
                                .size(11.5)
                                .strong()
                                .color(TEXT_SECONDARY),
                        );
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
                        if ui
                            .checkbox(
                                &mut cfg.separate_audio_tracks,
                                "Separate Audio Tracks (Game + Mic)",
                            )
                            .on_hover_text(
                                "Saves Game/Desktop and Microphone into separate MP4 audio tracks so you can balance or mute your mic later in the Mini-NLE Editor.",
                            )
                            .changed()
                        {
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: true,
                            });
                        }
                    });

                    cols[1].vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 7.0;
                        ui.label(
                            RichText::new("Game Detection & Notifications")
                                .size(11.5)
                                .strong()
                                .color(TEXT_SECONDARY),
                        );
                        if ui
                            .checkbox(&mut cfg.auto_detect_game, "Name Clips After the Game")
                            .on_hover_text(
                                "Uses the name of the open game to name, tag, and filter your saved clips.",
                            )
                            .changed()
                        {
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: false,
                            });
                        }
                        if ui
                            .checkbox(&mut cfg.show_save_overlay, "Save Overlay Toast")
                            .on_hover_text(
                                "Shows a sleek non-intrusive corner toast notification when you save a clip or drop a bookmark.",
                            )
                            .changed()
                        {
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: false,
                            });
                        }
                        if ui
                            .checkbox(&mut cfg.show_ready_overlay, "Recording Started Toast")
                            .on_hover_text(
                                "Shows a small corner pop-up when you open a game and Instant Replay starts.",
                            )
                            .changed()
                        {
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: false,
                            });
                        }
                        if ui.checkbox(&mut cfg.save_sound, "Save Chime").changed() {
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: false,
                            });
                        }
                    });
                });

                if !cfg.not_games.is_empty() {
                    ui.add_space(10.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                        ui.label(
                            RichText::new("Never Taken for a Game")
                                .size(11.5)
                                .strong()
                                .color(TEXT_SECONDARY),
                        );
                        let mut allow = None;
                        for exe in &cfg.not_games {
                            let chip = egui::Button::new(
                                RichText::new(format!("{exe}  ×"))
                                    .size(10.8)
                                    .color(TEXT_SECONDARY),
                            )
                            .fill(BG_WELL)
                            .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                            .corner_radius(CornerRadius::same(7));
                            if ui
                                .add(chip)
                                .on_hover_text("Let JIMPEE take this app for a game again")
                                .clicked()
                            {
                                allow = Some(exe.clone());
                            }
                        }
                        if let Some(exe) = allow {
                            cfg.not_games.retain(|other| *other != exe);
                            events.push(ClipsEvent::ConfigChanged {
                                restart_recorder: false,
                            });
                        }
                    });
                }
            });

            ui.add_space(12.0);

            // Card 4 — Hotkeys & Storage
            apple_card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("Hotkeys & Storage")
                        .strong()
                        .size(13.5)
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(
                        "Use '+' between modifiers and key (e.g. Ctrl+G, Ctrl+Alt+F9, F13). Leave empty to disable.",
                    )
                    .size(11.0)
                    .color(TEXT_MUTED),
                );
                ui.add_space(10.0);

                egui::Grid::new("clips_settings_hotkeys_grid")
                    .num_columns(2)
                    .spacing([20.0, 10.0])
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("Save Clip Hotkey")
                                .size(11.8)
                                .color(TEXT_SECONDARY),
                        );
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut cfg.save_hotkey)
                                    .hint_text("e.g. Ctrl+G")
                                    .desired_width(148.0),
                            );
                            let enter =
                                resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if enter
                                || ui
                                    .add(
                                        egui::Button::new(RichText::new("Set").size(11.0))
                                            .corner_radius(CornerRadius::same(6))
                                            .min_size(vec2(46.0, 24.0)),
                                    )
                                    .clicked()
                            {
                                events.push(ClipsEvent::HotkeyChanged);
                            }
                        });
                        ui.end_row();

                        ui.label(
                            RichText::new("Drop Bookmark Hotkey")
                                .size(11.8)
                                .color(TEXT_SECONDARY),
                        );
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut cfg.bookmark_hotkey)
                                    .hint_text("e.g. Ctrl+Alt+F9")
                                    .desired_width(148.0),
                            );
                            let enter =
                                resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if enter
                                || ui
                                    .add(
                                        egui::Button::new(RichText::new("Set").size(11.0))
                                            .corner_radius(CornerRadius::same(6))
                                            .min_size(vec2(46.0, 24.0)),
                                    )
                                    .clicked()
                            {
                                events.push(ClipsEvent::HotkeyChanged);
                            }
                        });
                        ui.end_row();

                        ui.label(
                            RichText::new("Clips Output Folder")
                                .size(11.8)
                                .color(TEXT_SECONDARY),
                        );
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let folder_path = resolve_clips_folder_display(&cfg.output_dir);
                            egui::Frame::new()
                                .fill(BG_WELL)
                                .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(egui::Margin::symmetric(8, 4))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(folder_path)
                                            .size(11.0)
                                            .color(TEXT_PRIMARY),
                                    );
                                });
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("Open Folder").size(11.2))
                                        .corner_radius(CornerRadius::same(7))
                                        .min_size(vec2(92.0, 26.0)),
                                )
                                .clicked()
                            {
                                events.push(ClipsEvent::OpenClipsFolder);
                            }
                        });
                        ui.end_row();
                    });

                if !st.error_msg.is_empty() {
                    ui.add_space(8.0);
                    ui.label(RichText::new(&st.error_msg).size(11.2).color(DANGER_RED));
                } else if st.status_msg.contains("hotkey") {
                    ui.add_space(8.0);
                    ui.label(RichText::new(&st.status_msg).size(11.2).color(ACCENT_GREEN));
                }
            });
        });

    events
}

// ============================================================================
// 4. Clips Gallery View (Clean Instant Replay Header + Game Filters + 16:9 Cards)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayTone {
    Ready,
    Waiting,
    Off,
}

/// What Instant Replay is doing, in one line.
fn replay_status(cfg: &ClipsConfig, rt: &ClipsRuntimeState) -> (String, ReplayTone) {
    let with_game = |state: &str| match rt.active_game.as_str() {
        "" => state.to_string(),
        game => format!("{state} · {game}"),
    };
    if !cfg.enabled {
        ("Replay Off".into(), ReplayTone::Off)
    } else if let Some(seconds) = rt.closed_seconds_left {
        let game = match rt.closed_game.as_str() {
            "" => "Game",
            game => game,
        };
        (
            format!("{game} closed · last clip can be saved for {seconds} s"),
            ReplayTone::Waiting,
        )
    } else if rt.waiting_for_game {
        ("Waiting for a game".into(), ReplayTone::Waiting)
    } else if rt.running && rt.can_save {
        let place = match cfg.replay_storage {
            ReplayStorage::Memory => "in memory",
            ReplayStorage::Disk => "on disk",
        };
        (
            format!(
                "{} · last {:.0} s {place}",
                with_game("Ready"),
                rt.buffered_seconds
            ),
            ReplayTone::Ready,
        )
    } else if rt.running || rt.last_error.is_empty() {
        (with_game("Getting ready"), ReplayTone::Waiting)
    } else {
        ("Stopped".into(), ReplayTone::Off)
    }
}

/// The status line under the Instant Replay title, and what to do about it.
fn show_replay_status(
    ui: &mut Ui,
    st: &mut ClipsUiState,
    cfg: &mut ClipsConfig,
    rt: &ClipsRuntimeState,
    events: &mut Vec<ClipsEvent>,
) {
    let (text, tone) = replay_status(cfg, rt);
    let color = match tone {
        ReplayTone::Ready => ACCENT_GREEN,
        ReplayTone::Waiting => ACCENT_AMBER,
        ReplayTone::Off => TEXT_MUTED,
    };
    ui.horizontal_wrapped(|ui| {
        status_dot(ui, color, tone == ReplayTone::Ready);
        ui.label(RichText::new(text).size(11.8).color(color));
        if cfg.enabled && !rt.active_game_exe.is_empty() {
            let button =
                egui::Button::new(RichText::new("Not a game").size(10.8).color(TEXT_SECONDARY))
                    .fill(BG_WELL)
                    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                    .corner_radius(CornerRadius::same(7));
            if ui
                .add(button)
                .on_hover_text(format!(
                    "JIMPEE will ignore {} from now on. You can undo this in Settings.",
                    rt.active_game_exe
                ))
                .clicked()
            {
                cfg.mark_not_game(&rt.active_game_exe);
                st.error_msg.clear();
                st.status_msg = format!(
                    "{} is no longer taken for a game. You can undo this in Settings.",
                    rt.active_game_exe
                );
                events.push(ClipsEvent::ConfigChanged {
                    // Forget what was kept of it, unless replay runs whatever is open
                    restart_recorder: cfg.replay_mode == ReplayMode::WhileGameOpen,
                });
            }
        }
    });
    if cfg.enabled && !rt.taken_hotkeys.is_empty() {
        let (keys, is, them) = match rt.taken_hotkeys.as_slice() {
            [one] => (one.clone(), "is", "another one"),
            all => (all.join(" and "), "are", "others"),
        };
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!(
                "{keys} {is} used by another app, so JIMPEE cannot react to it. Choose {them} in Settings."
            ))
            .size(11.2)
            .color(ACCENT_AMBER),
        );
    }
}

fn render_clips_gallery_view(
    ui: &mut Ui,
    st: &mut ClipsUiState,
    cfg: &mut ClipsConfig,
    rt: &ClipsRuntimeState,
    tools: &StudioToolsStatus,
) -> Vec<ClipsEvent> {
    let mut events = Vec::new();
    let ctx = ui.ctx().clone();
    let scanning = st.redetect_wait_gen.is_some();

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 1. Sleek Single-Row Instant Replay Header Card
            apple_card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());

                // The title and the buttons share a row when there is room for both
                let one_row = ui.available_width() >= 780.0;
                let can_save = rt.can_save && !st.busy;
                let mut controls = |ui: &mut Ui, st: &mut ClipsUiState, cfg: &mut ClipsConfig| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let settings_btn = egui::Button::new(
                            RichText::new("⚙ Settings")
                                .size(11.3)
                                .color(TEXT_PRIMARY),
                        )
                        .fill(BG_WELL)
                        .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                        .corner_radius(CornerRadius::same(8))
                        .min_size(vec2(88.0, 28.0));
                        if ui
                            .add(settings_btn)
                            .on_hover_text(
                                "Configure capture quality, GPU encoder, audio tracks, hotkeys & output folder",
                            )
                            .clicked()
                        {
                            st.show_settings = true;
                        }

                        if !tools.ready() {
                            let btn = egui::Button::new(
                                RichText::new("Install FFmpeg (Portable)")
                                    .size(11.2)
                                    .color(Color32::WHITE),
                            )
                            .fill(ACCENT_BLUE)
                            .corner_radius(CornerRadius::same(8))
                            .min_size(vec2(150.0, 28.0));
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
                            .fill(if can_save {
                                ACCENT_BLUE
                            } else {
                                BG_WELL
                            })
                            .corner_radius(CornerRadius::same(8))
                            .min_size(vec2(142.0, 28.0));

                            if ui.add_enabled(can_save, save_btn).clicked() {
                                events.push(ClipsEvent::SaveReplayNow);
                            }

                            // Quick ★ Bookmark button right next to Save Clip Now
                            let bm_label = if rt.bookmark_count > 0 {
                                format!("★ Bookmark ({})", rt.bookmark_count)
                            } else {
                                "★ Bookmark".to_string()
                            };
                            let bm_btn = egui::Button::new(
                                RichText::new(bm_label)
                                    .size(11.2)
                                    .strong()
                                    .color(if can_save {
                                        ACCENT_AMBER
                                    } else {
                                        TEXT_MUTED
                                    }),
                            )
                            .fill(if can_save {
                                Color32::from_rgba_unmultiplied(255, 159, 10, 24)
                            } else {
                                BG_WELL
                            })
                            .stroke(Stroke::new(
                                1.0_f32,
                                if can_save {
                                    Color32::from_rgba_unmultiplied(255, 159, 10, 110)
                                } else {
                                    BORDER_HAIRLINE
                                },
                            ))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(vec2(96.0, 28.0));

                            let bm_tip = if cfg.bookmark_hotkey.trim().is_empty() {
                                "Drop a highlight bookmark in the live replay buffer".to_string()
                            } else {
                                format!(
                                    "Drop a highlight bookmark in the live replay buffer (Global Hotkey: {})",
                                    cfg.bookmark_hotkey
                                )
                            };
                            if ui
                                .add_enabled(can_save, bm_btn)
                                .on_hover_text(bm_tip)
                                .clicked()
                            {
                                events.push(ClipsEvent::AddBookmark);
                            }

                            ui.add_space(4.0);
                            if apple_toggle(ui, &mut cfg.enabled, true).changed() {
                                events.push(ClipsEvent::ToggleReplay);
                            }
                        }
                    });
                };

                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("Instant Replay")
                            .strong()
                            .size(13.5)
                            .color(TEXT_PRIMARY),
                    );
                    help_tip(
                        ui,
                        match cfg.replay_mode {
                            ReplayMode::WhileGameOpen => "Gets ready when you open a game and keeps the last moments until you quit it. A video is saved only when you ask for it.",
                            ReplayMode::Always => "Always keeps the last moments of your screen. A video is saved only when you ask for it.",
                        },
                    );

                    // Active Encoder + Codec + Zero-Copy status pill
                    draw_encoder_status_badge(ui, cfg, rt, scanning);

                    if one_row {
                        controls(ui, st, cfg);
                    }
                });
                if !one_row {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| controls(ui, st, cfg));
                }
                ui.add_space(6.0);
                show_replay_status(ui, st, cfg, rt, &mut events);

                if !rt.last_error.is_empty() || !st.error_msg.is_empty() || !st.status_msg.is_empty()
                {
                    ui.add_space(7.0);
                    if !st.error_msg.is_empty() {
                        ui.label(RichText::new(&st.error_msg).size(11.2).color(DANGER_RED));
                    } else if !rt.last_error.is_empty() {
                        ui.label(RichText::new(&rt.last_error).size(11.2).color(ACCENT_AMBER));
                    } else if !st.status_msg.is_empty() {
                        ui.label(
                            RichText::new(&st.status_msg)
                                .size(11.2)
                                .color(if st.busy || scanning {
                                    ACCENT_CYAN
                                } else {
                                    ACCENT_GREEN
                                }),
                        );
                    }
                }
            });

            ui.add_space(12.0);

            // Collect distinct non-empty game names from saved clips for Game Filter Chips
            let distinct_games: Vec<String> = st
                .clips
                .iter()
                .map(|c| c.game_name.trim())
                .filter(|g| !g.is_empty())
                .map(ToOwned::to_owned)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();

            // Clear stale game filter if no clip currently belongs to that game
            if let Some(sel) = &st.selected_game_filter {
                if !distinct_games.iter().any(|g| g.eq_ignore_ascii_case(sel)) {
                    st.selected_game_filter = None;
                }
            }

            let q_lower = st.search_query.trim().to_ascii_lowercase();
            let filtered_indices: Vec<usize> = st
                .clips
                .iter()
                .enumerate()
                .filter(|(_, clip)| {
                    if let Some(game) = &st.selected_game_filter {
                        if !clip.game_name.eq_ignore_ascii_case(game) {
                            return false;
                        }
                    }
                    if !q_lower.is_empty() {
                        let name_hit = clip.name.to_ascii_lowercase().contains(&q_lower);
                        let game_hit = clip.game_name.to_ascii_lowercase().contains(&q_lower);
                        if !name_hit && !game_hit {
                            return false;
                        }
                    }
                    true
                })
                .map(|(i, _)| i)
                .collect();

            // 2. Gallery Header + Search + Actions
            ui.horizontal_wrapped(|ui| {
                let count_txt = if filtered_indices.len() == st.clips.len() {
                    format!("Saved Clips ({})", st.clips.len())
                } else {
                    format!("Saved Clips ({} / {})", filtered_indices.len(), st.clips.len())
                };
                ui.label(
                    RichText::new(count_txt)
                        .strong()
                        .size(13.0)
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new("· Click any clip to cut, mix tracks, frame 9:16 & share to Discord")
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
                    if !st.search_query.is_empty() && ui.small_button("×").clicked() {
                        st.search_query.clear();
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut st.search_query)
                            .hint_text("Search clips or game...")
                            .desired_width(156.0),
                    );
                });
            });

            // Clickable Game Filter Chips row (when at least one clip has a detected game_name)
            if !distinct_games.is_empty() {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.spacing_mut().item_spacing.y = 4.0;

                    let all_active = st.selected_game_filter.is_none();
                    let all_btn = egui::Button::new(
                        RichText::new(format!("All ({})", st.clips.len()))
                            .size(11.0)
                            .color(if all_active { Color32::WHITE } else { TEXT_SECONDARY }),
                    )
                    .fill(if all_active { ACCENT_BLUE } else { BG_CARD })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if all_active {
                            ACCENT_BLUE
                        } else {
                            BORDER_HAIRLINE
                        },
                    ))
                    .corner_radius(CornerRadius::same(12));
                    if ui.add(all_btn).clicked() {
                        st.selected_game_filter = None;
                    }

                    for game in &distinct_games {
                        let active = st
                            .selected_game_filter
                            .as_deref()
                            .map(|g| g.eq_ignore_ascii_case(game))
                            .unwrap_or(false);
                        let game_count = st
                            .clips
                            .iter()
                            .filter(|c| c.game_name.eq_ignore_ascii_case(game))
                            .count();
                        let chip = egui::Button::new(
                            RichText::new(format!("🎮 {game} ({game_count})"))
                                .size(11.0)
                                .color(if active { Color32::WHITE } else { TEXT_SECONDARY }),
                        )
                        .fill(if active {
                            Color32::from_rgba_unmultiplied(191, 90, 242, 60)
                        } else {
                            BG_CARD
                        })
                        .stroke(Stroke::new(
                            1.0_f32,
                            if active {
                                ACCENT_PURPLE
                            } else {
                                BORDER_HAIRLINE
                            },
                        ))
                        .corner_radius(CornerRadius::same(12));
                        if ui.add(chip).clicked() {
                            st.selected_game_filter = if active {
                                None
                            } else {
                                Some(game.clone())
                            };
                        }
                    }
                });
            }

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
                                match cfg.replay_mode {
                                    ReplayMode::WhileGameOpen => "1. Turn on Instant Replay above, then open a game: it gets ready by itself",
                                    ReplayMode::Always => "1. Turn on Instant Replay above: it stays ready all the time",
                                },
                            )
                            .size(12.0)
                            .color(TEXT_SECONDARY),
                        );
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new(format!(
                                "2. Press {} to save the last {} s (or {} to drop a ★ Bookmark)",
                                cfg.save_hotkey, cfg.buffer_seconds, cfg.bookmark_hotkey
                            ))
                            .size(12.0)
                            .color(TEXT_SECONDARY),
                        );
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new(
                                "3. Click any saved clip to open the Mini-NLE Editor, cut dead moments, balance Game/Mic & export",
                            )
                            .size(12.0)
                            .color(TEXT_SECONDARY),
                        );
                    });
                });
            } else if filtered_indices.is_empty() {
                apple_card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.vertical_centered(|ui| {
                        ui.add_space(28.0);
                        ui.label(
                            RichText::new("No clips match your current game or search filter.")
                                .size(13.0)
                                .color(TEXT_SECONDARY),
                        );
                        ui.add_space(8.0);
                        if ui.button("Clear Filters").clicked() {
                            st.selected_game_filter = None;
                            st.search_query.clear();
                        }
                        ui.add_space(24.0);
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

                for row in filtered_indices.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for &clip_idx in row {
                            let clip = &clips[clip_idx];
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

                                        // Clicking thumbnail opens the Mini-NLE Clip Video Editor!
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

                                        // Crisp metadata badges: game_name, 2 Tracks, ★ N bookmarks
                                        let has_badges = !clip.game_name.is_empty()
                                            || clip.has_separate_tracks
                                            || !clip.bookmarks.is_empty();
                                        if has_badges {
                                            ui.add_space(4.0);
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing.x = 5.0;
                                                ui.spacing_mut().item_spacing.y = 3.0;
                                                if !clip.game_name.is_empty() {
                                                    draw_inline_pill(
                                                        ui,
                                                        &format!("🎮 {}", clip.game_name),
                                                        ACCENT_PURPLE,
                                                    );
                                                }
                                                if clip.has_separate_tracks {
                                                    draw_inline_pill(ui, "2 Tracks", ACCENT_CYAN);
                                                }
                                                if !clip.bookmarks.is_empty() {
                                                    draw_inline_pill(
                                                        ui,
                                                        &format!("★ {}", clip.bookmarks.len()),
                                                        ACCENT_AMBER,
                                                    );
                                                }
                                            });
                                        }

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
                                                    "Open in Mini-NLE Clip Editor to cut segments, adjust Game/Mic audio, frame 9:16 & share to Discord",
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

fn draw_pill_selector<T: Copy + PartialEq>(
    ui: &mut Ui,
    options: &[(T, &str)],
    value: &mut T,
) -> bool {
    let mut changed = false;
    egui::Frame::new()
        .fill(BG_WELL)
        .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(egui::Margin::same(2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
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
        });
    changed
}

fn draw_inline_pill(ui: &mut Ui, text: &str, accent: Color32) {
    let _ = draw_inline_pill_resp(ui, text, accent);
}

fn draw_inline_pill_resp(ui: &mut Ui, text: &str, accent: Color32) -> egui::Response {
    egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(
            accent.r(),
            accent.g(),
            accent.b(),
            24,
        ))
        .stroke(Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 88),
        ))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(10.0).color(accent));
        })
        .response
}

fn draw_thumb_pill(p: &egui::Painter, top_left: Pos2, text: &str, color: Color32) {
    let w = (text.chars().count() as f32 * 5.8 + 12.0).max(38.0);
    let r = Rect::from_min_size(top_left, vec2(w, 16.0));
    p.rect_filled(
        r,
        CornerRadius::same(5),
        Color32::from_rgba_unmultiplied(12, 14, 18, 205),
    );
    p.text(
        r.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::proportional(10.0),
        color,
    );
}

fn draw_dashed_line(
    p: &egui::Painter,
    from: Pos2,
    to: Pos2,
    dash_len: f32,
    gap_len: f32,
    stroke: Stroke,
) {
    let delta = to - from;
    let total = delta.length();
    if total <= 0.5 {
        return;
    }
    let dir = delta / total;
    let step = (dash_len + gap_len).max(1.0);
    let mut dist = 0.0;
    while dist < total {
        let seg_end = (dist + dash_len).min(total);
        p.line_segment([from + dir * dist, from + dir * seg_end], stroke);
        dist += step;
    }
}

fn draw_dashed_rect(p: &egui::Painter, r: Rect, dash_len: f32, gap_len: f32, stroke: Stroke) {
    let tl = r.left_top();
    let tr = r.right_top();
    let br = r.right_bottom();
    let bl = r.left_bottom();
    draw_dashed_line(p, tl, tr, dash_len, gap_len, stroke);
    draw_dashed_line(p, tr, br, dash_len, gap_len, stroke);
    draw_dashed_line(p, br, bl, dash_len, gap_len, stroke);
    draw_dashed_line(p, bl, tl, dash_len, gap_len, stroke);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nle_9x16_crop_rect_centering_panning_and_clamping() {
        let stage = Rect::from_min_size(pos2(100.0, 50.0), vec2(1600.0, 900.0));
        let expected_w = 900.0 * (9.0 / 16.0);

        // Centered crop (pan = 0.0)
        let centered = compute_9x16_crop_rect(stage, 0.0);
        assert!((centered.width() - expected_w).abs() < 1e-3);
        assert!((centered.height() - 900.0).abs() < 1e-3);
        assert!((centered.center().x - stage.center().x).abs() < 1e-3);
        assert_eq!(centered.min.y, stage.min.y);
        assert_eq!(centered.max.y, stage.max.y);

        // Full left pan (-1.0) aligns flush with stage left edge
        let left = compute_9x16_crop_rect(stage, -1.0);
        assert!((left.min.x - stage.min.x).abs() < 1e-3);
        assert!((left.width() - expected_w).abs() < 1e-3);

        // Full right pan (+1.0) aligns flush with stage right edge
        let right = compute_9x16_crop_rect(stage, 1.0);
        assert!((right.max.x - stage.max.x).abs() < 1e-3);
        assert!((right.width() - expected_w).abs() < 1e-3);

        // Out-of-bounds and NaN offsets clamp safely inside stage
        let clamped_lo = compute_9x16_crop_rect(stage, -5.0);
        assert!((clamped_lo.min.x - stage.min.x).abs() < 1e-3);
        let clamped_hi = compute_9x16_crop_rect(stage, 9.0);
        assert!((clamped_hi.max.x - stage.max.x).abs() < 1e-3);
        let nan_pan = compute_9x16_crop_rect(stage, f32::NAN);
        assert!((nan_pan.center().x - stage.center().x).abs() < 1e-3);

        // Stage narrower than 9:16 fills stage width without overflowing
        let narrow = Rect::from_min_size(pos2(10.0, 20.0), vec2(300.0, 900.0));
        let narrow_crop = compute_9x16_crop_rect(narrow, 0.5);
        assert!((narrow_crop.width() - 300.0).abs() < 1e-3);
        assert!((narrow_crop.min.x - narrow.min.x).abs() < 1e-3);
    }

    fn ready(game: &str) -> ClipsRuntimeState {
        ClipsRuntimeState {
            running: true,
            can_save: true,
            buffered_seconds: 60.0,
            active_game: game.into(),
            active_game_exe: if game.is_empty() { "" } else { "game.exe" }.into(),
            encoder_label: "NVIDIA NVENC".into(),
            is_hardware_gpu: true,
            is_zero_copy: true,
            codec_label: "H.264".into(),
            ..Default::default()
        }
    }

    fn waiting() -> ClipsRuntimeState {
        ClipsRuntimeState {
            running: false,
            can_save: false,
            buffered_seconds: 0.0,
            waiting_for_game: true,
            ..ready("")
        }
    }

    fn just_closed() -> ClipsRuntimeState {
        ClipsRuntimeState {
            can_save: true,
            closed_game: "Valorant".into(),
            closed_seconds_left: Some(42),
            ..waiting()
        }
    }

    #[test]
    fn replay_status_says_what_the_spec_shows() {
        let on = ClipsConfig {
            enabled: true,
            ..Default::default()
        };
        let on_disk = ClipsConfig {
            replay_storage: ReplayStorage::Disk,
            ..on.clone()
        };
        let filling = ClipsRuntimeState {
            buffered_seconds: 23.4,
            ..ready("Valorant")
        };
        let starting = ClipsRuntimeState {
            can_save: false,
            buffered_seconds: 0.0,
            ..ready("Valorant")
        };
        let failed = ClipsRuntimeState {
            running: false,
            last_error: "The disk is full".into(),
            ..starting.clone()
        };
        for (cfg, rt, text, tone) in [
            (&on, waiting(), "Waiting for a game", ReplayTone::Waiting),
            (
                &on,
                filling,
                "Ready · Valorant · last 23 s in memory",
                ReplayTone::Ready,
            ),
            (
                &on_disk,
                ready(""),
                "Ready · last 60 s on disk",
                ReplayTone::Ready,
            ),
            (
                &on,
                just_closed(),
                "Valorant closed · last clip can be saved for 42 s",
                ReplayTone::Waiting,
            ),
            (
                &on,
                starting,
                "Getting ready · Valorant",
                ReplayTone::Waiting,
            ),
            (&on, failed, "Stopped", ReplayTone::Off),
            (
                &ClipsConfig::default(),
                ClipsRuntimeState::default(),
                "Replay Off",
                ReplayTone::Off,
            ),
        ] {
            assert_eq!(replay_status(cfg, &rt), (text.to_string(), tone));
        }
    }

    /// Draws the page like the app does; returns every text with its place.
    fn draw_page(
        width: f32,
        settings: bool,
        cfg: &ClipsConfig,
        rt: &ClipsRuntimeState,
    ) -> Vec<(String, Rect)> {
        let ctx = egui::Context::default();
        apply_jimpee_theme(&ctx);
        let tools = StudioToolsStatus {
            ffmpeg_path: Some("ffmpeg.exe".into()),
            yt_dlp_path: Some("yt-dlp.exe".into()),
        };
        let mut st = ClipsUiState {
            show_settings: settings,
            ..Default::default()
        };
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 1400.0))),
            ..Default::default()
        };
        let mut texts = Vec::new();
        for _ in 0..3 {
            let mut cfg = cfg.clone();
            let output = ctx.run(input.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let events = render_clips_view(ui, &mut st, &mut cfg, rt, &tools, false);
                    assert!(events.is_empty(), "nobody clicked: {events:?}");
                });
            });
            texts = output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => {
                        Some((t.galley.text().to_string(), t.visual_bounding_rect()))
                    }
                    _ => None,
                })
                .filter(|(text, _)| !text.trim().is_empty())
                .collect();
        }
        texts
    }

    #[test]
    fn clips_page_lays_out_in_every_state() {
        let on = ClipsConfig {
            enabled: true,
            not_games: vec!["player.exe".into(), "some-other-long-name.exe".into()],
            ..Default::default()
        };
        let long_name = "Warhammer 40,000: Space Marine 2 - Anniversary Edition";
        let shortcut_taken = ClipsRuntimeState {
            taken_hotkeys: vec!["Ctrl+G".into()],
            ..ready(long_name)
        };
        let states = [
            (ClipsConfig::default(), ClipsRuntimeState::default()),
            (on.clone(), waiting()),
            (on.clone(), just_closed()),
            (on.clone(), ready("Valorant")),
            (on.clone(), shortcut_taken),
        ];
        for width in [1024.0_f32, 740.0] {
            for (cfg, rt) in &states {
                for settings in [false, true] {
                    let texts = draw_page(width, settings, cfg, rt);
                    assert!(texts.len() > 5);
                    for (i, (text, place)) in texts.iter().enumerate() {
                        assert!(
                            place.left() >= 0.0 && place.right() <= width,
                            "{text:?} leaves a page {width} wide: {place:?}"
                        );
                        for (other, there) in &texts[i + 1..] {
                            assert!(
                                !place.shrink(1.0).intersects(there.shrink(1.0)),
                                "{text:?} and {other:?} overlap at {width}: {place:?} {there:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn clips_page_shows_what_matters_in_each_state() {
        let mut cfg = ClipsConfig {
            enabled: true,
            ..Default::default()
        };
        let says = |settings: bool, cfg: &ClipsConfig, rt: &ClipsRuntimeState, what: &str| {
            draw_page(1024.0, settings, cfg, rt)
                .iter()
                .any(|(text, _)| text.contains(what))
        };
        assert!(says(false, &cfg, &ready("Valorant"), "Not a game"));
        assert!(!says(false, &cfg, &waiting(), "Not a game"));

        let mut rt = ready("Valorant");
        assert!(!says(false, &cfg, &rt, "another app"));
        rt.taken_hotkeys = vec!["Ctrl+G".into()];
        assert!(says(false, &cfg, &rt, "Ctrl+G is used by another app"));

        let need = audio_windows::replay_estimate(&cfg);
        let memory = format!("{} MB", need.memory_mb);
        assert!(says(true, &cfg, &rt, &memory), "{memory}");
        cfg.replay_storage = ReplayStorage::Disk;
        assert!(!says(true, &cfg, &rt, &memory));
        let disk = format!("{:.0} GB per hour", need.disk_gb_per_hour);
        assert!(says(true, &cfg, &rt, &disk), "{disk}");

        assert!(!says(true, &cfg, &rt, "player.exe"));
        cfg.mark_not_game("Player.exe");
        assert!(says(true, &cfg, &rt, "player.exe"));
    }
}
