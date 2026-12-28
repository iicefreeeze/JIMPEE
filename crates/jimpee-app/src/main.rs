#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bug_report_modal;
mod channel_dsp_view;
mod clips_view;
mod eq_widget;
mod mic_view;
mod mixer_view;
mod routing_worker;
mod settings_modal;
mod setup_view;
mod soundboard_view;
mod studio_view;
mod theme;
mod tray;
mod widgets;

use audio_core::{
    built_in_presets, load_config, save_config, save_preset_file, AudioDeviceInfo,
    AudioSessionInfo, ChannelId, DriverStatus, EqPreset, JimpeeConfig, MeterSnapshot, MicApoStatus,
    SoundClip,
};
use audio_windows::{
    check_driver_status, check_for_updates, check_mic_apo_status, check_studio_tools,
    clips_output_dir, collect_diagnostics, copy_file_to_clipboard, default_physical_capture_device,
    delete_clip_file, download_and_apply_update, download_youtube_media, driver_status_from,
    export_clip_for_soundboard, export_clip_mp3, export_nle_clip, extract_preview_frame_rgb,
    find_process_main_hwnd, install_mic_apo, install_studio_tools, install_virtual_drivers,
    is_start_with_windows_enabled, list_audio_devices, list_audio_sessions, list_saved_clips,
    load_clip_for_editor, load_clip_sidecar, load_local_media, open_clip_in_player,
    open_url_in_browser, parse_hotkey, pick_cookies_txt_file, pick_sound_files,
    pick_studio_media_file, post_close_window, probe_clip_tracks, release_endpoint,
    render_nle_preview_audio, restore_and_focus_window, reveal_clip_in_explorer, save_clip_sidecar,
    saved_cookies_txt_path, set_start_with_windows, start_native_file_drag,
    submit_bug_report_default, sync_session_volumes, uninstall_mic_apo, windows_boot_unix_secs,
    AudioEngine, BugReportSubmitResult, ClipEditorMedia, ClipRecorder, ClipSidecarMeta,
    ClipTrackInfo, ClipVideoPlayer, ClipsRuntimeState, DiagnosticSnapshot, DiscordTier,
    GlobalHotkeyManager, HotkeyAction, LoadedStudioMedia, RgbFrame, SavedClipInfo,
    SingleInstanceGuard, SingleInstanceStatus, SoundboardPlayer, SoundboardRuntimeState,
    StudioEditParams, StudioLoopbackRecorder, StudioPreviewPlayer, StudioPreviewState,
    StudioToolsStatus, UpdateCheckResult, CURRENT_VERSION, GITHUB_REPO,
};
use bug_report_modal::{render_bug_report_modal, BugReportAction, BugReportUiState};
use channel_dsp_view::{render_channel_dsp_view, ChannelViewEvent};
use clips_view::{
    render_clips_view, render_discord_drop_popup_viewport, ClipEditorState, ClipsEvent,
    ClipsUiState, DiscordDropPopupState,
};
use egui::{pos2, vec2, Color32, CornerRadius, Rect, RichText, Sense, Stroke};
use eq_widget::EqUiState;
use mic_view::{render_mic_view, MicUiState, MicViewEvent};
use mixer_view::{render_mixer_view, MixerEvent, MixerUiState};
use parking_lot::Mutex;
use routing_worker::{release_app, release_apps_on_quit, DeviceRefresh, RoutingWorker};
use settings_modal::{render_settings_modal, SettingsAction, UpdateUiStatus, UpdaterUiState};
use setup_view::{render_setup_view, SetupEvent, SetupStep, SetupUiState, SetupViewContext};
use soundboard_view::{render_soundboard_view, SoundboardEvent, SoundboardUiState};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use studio_view::{render_studio_view, StudioEvent, StudioUiState};
use theme::*;
use tray::{TrayAction, TrayController};

/// Process-wide serializer for `save_config` so UI, hotkey, tray, and APO threads never race on `config.json.tmp`.
static CONFIG_SAVE_LOCK: Mutex<()> = Mutex::new(());
static CONFIG_SAVE_SEQ: AtomicU64 = AtomicU64::new(0);
static CONFIG_SAVED_SEQ: AtomicU64 = AtomicU64::new(0);
static NEXT_CLIP_SEQ: AtomicU64 = AtomicU64::new(1);

fn save_config_serialized(cfg: &JimpeeConfig) {
    let seq = CONFIG_SAVE_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
    let _guard = CONFIG_SAVE_LOCK.lock();
    if let Err(e) = save_config(cfg) {
        log::warn!("Failed to save JIMPEE config: {e}");
    } else {
        CONFIG_SAVED_SEQ.fetch_max(seq, Ordering::Release);
    }
}

fn spawn_save_config_serialized(cfg: JimpeeConfig) {
    let seq = CONFIG_SAVE_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
    let _ = std::thread::Builder::new()
        .name("jimpee-config-save".into())
        .spawn(move || {
            let _guard = CONFIG_SAVE_LOCK.lock();
            if seq < CONFIG_SAVED_SEQ.load(Ordering::Acquire) {
                return;
            }
            if let Err(e) = save_config(&cfg) {
                log::warn!("Failed to save JIMPEE config: {e}");
            } else {
                CONFIG_SAVED_SEQ.fetch_max(seq, Ordering::Release);
            }
        });
}

fn next_sound_clip_id() -> String {
    let seq = NEXT_CLIP_SEQ.fetch_add(1, Ordering::Relaxed);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("clip_{ms}_{seq}")
}

fn wake_ui_if_visible(ctx: &egui::Context, hidden: &AtomicBool, minimized: &AtomicBool) {
    if !hidden.load(Ordering::Acquire) && !minimized.load(Ordering::Acquire) {
        ctx.request_repaint();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppCategory {
    Audio,
    Soundboard,
    Clips,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SoundboardTab {
    Pads,
    Studio,
}

enum ClipsBgMsg {
    GalleryLoaded(Vec<SavedClipInfo>),
    ClipSaved(SavedClipInfo),
    EditorLoaded {
        media: ClipEditorMedia,
        track_info: ClipTrackInfo,
        sidecar: ClipSidecarMeta,
    },
    PreviewFrame {
        gen_id: u64,
        frame: RgbFrame,
    },
    PreviewAudioRendered {
        gen_id: u64,
        samples: Vec<f32>,
    },
    PreviewAudioFailed {
        gen_id: u64,
    },
    NleExportReady {
        clip: SavedClipInfo,
        tier: Option<DiscordTier>,
    },
    ToolsReady {
        status: StudioToolsStatus,
        recorder: Arc<ClipRecorder>,
        message: String,
    },
    DropPopupFeedback(String),
    Status(String),
    Error(String),
}

enum StudioBgMsg {
    Loading(String),
    Progress(f32, String),
    ToolsChecked(StudioToolsStatus),
    CookiesLoaded,
    MediaLoaded(LoadedStudioMedia),
    ExportedToSoundboard { clip_name: String, wav_path: String },
    ExportedFile(String),
    Error(String),
}

enum UpdateBgMsg {
    CheckDone(UpdateCheckResult),
    ApplyProgress(f32, String),
    ApplyReadyToQuit,
    ApplyError(String),
    StartWithWindowsStatus(bool),
    StartWithWindowsError(String, bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Mixer,
    Game,
    Chat,
    Media,
    Aux,
    Mic,
}

impl ActiveTab {
    fn from_channel(ch: ChannelId) -> Self {
        match ch {
            ChannelId::Master => ActiveTab::Mixer,
            ChannelId::Game => ActiveTab::Game,
            ChannelId::Chat => ActiveTab::Chat,
            ChannelId::Media => ActiveTab::Media,
            ChannelId::Aux => ActiveTab::Aux,
            ChannelId::Mic => ActiveTab::Mic,
        }
    }
}

struct BgTaskResult {
    feedback: Option<String>,
    devices: Option<Vec<AudioDeviceInfo>>,
    driver_status: Option<DriverStatus>,
    apo_status: Option<MicApoStatus>,
}

/// Attaches the Direct Mic APO to `dev_id` (elevated, hidden window, single UAC prompt), then
/// restarts the engine and refreshes status. Shared by the manual button and the boot auto-reattach.
fn apo_attach_job(
    dev_id: &str,
    cfg_arc: &Arc<Mutex<JimpeeConfig>>,
    eng_arc: &Arc<Mutex<AudioEngine>>,
) -> BgTaskResult {
    match install_mic_apo(dev_id) {
        Ok(msg) => {
            let devices = list_audio_devices();
            let cfg = cfg_arc.lock().clone();
            let driver_status = check_driver_status(&cfg);
            let mut eng = eng_arc.lock();
            eng.update_config(cfg.clone());
            eng.start();
            let vmap = eng.virtual_endpoint_map();
            let live = eng.meter_snapshot().mic_apo_active;
            drop(eng);
            sync_session_volumes(&cfg, &vmap);
            let apo_status = check_mic_apo_status(live);
            BgTaskResult {
                feedback: Some(msg),
                devices: Some(devices),
                driver_status: Some(driver_status),
                apo_status: Some(apo_status),
            }
        }
        Err(e) => BgTaskResult {
            feedback: Some(format!("APO setup: {e}")),
            devices: None,
            driver_status: None,
            apo_status: None,
        },
    }
}

/// At every Windows boot (once), silently re-attaches the Direct Mic APO to the current microphone
/// if it was previously installed and is not already live. Runs fully in the background (no console
/// window); the only thing shown is the Windows UAC prompt.
fn spawn_auto_reattach_apo(
    cfg_arc: Arc<Mutex<JimpeeConfig>>,
    eng_arc: Arc<Mutex<AudioEngine>>,
    busy: Arc<AtomicBool>,
    result_slot: Arc<Mutex<Option<BgTaskResult>>>,
    req_sess: Arc<AtomicBool>,
    ctx: egui::Context,
) {
    let _ = std::thread::Builder::new()
        .name("jimpee-apo-auto".into())
        .spawn(move || {
            if !cfg_arc.lock().auto_reattach_mic_apo {
                return;
            }
            // Let the engine, Focusrite/USB drivers & Windows audio stack settle after login.
            std::thread::sleep(Duration::from_secs(5));
            for _ in 0..4 {
                if eng_arc.lock().meter_snapshot().mic_apo_active {
                    return; // already live, no UAC needed
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            // Only for people who already enabled Direct Mic APO once (never nag new users).
            if !check_mic_apo_status(false).installed {
                return;
            }
            // Only once per Windows boot (relaunching JIMPEE or updating must not re-prompt).
            let boot = windows_boot_unix_secs();
            {
                let last = cfg_arc.lock().apo_last_auto_boot;
                if last != 0 && boot.abs_diff(last) <= 120 {
                    return;
                }
            }
            let devices = list_audio_devices();
            let target = cfg_arc
                .lock()
                .channels
                .get(&ChannelId::Mic)
                .and_then(|c| c.device_id.clone())
                .or_else(|| default_physical_capture_device(&devices).map(|d| d.id));
            let Some(dev_id) = target else {
                return;
            };
            if busy.swap(true, Ordering::AcqRel) {
                return;
            }
            {
                let mut cfg = cfg_arc.lock();
                cfg.apo_last_auto_boot = boot;
                save_config_serialized(&cfg);
            }
            log::info!("[apo-auto] re-attaching Direct Mic APO to current microphone");
            let res = apo_attach_job(&dev_id, &cfg_arc, &eng_arc);
            *result_slot.lock() = Some(res);
            req_sess.store(true, Ordering::Release);
            busy.store(false, Ordering::Release);
            ctx.request_repaint();
        });
}

struct CaptureSequence {
    out_dir: std::path::PathBuf,
    step: usize,
    frames_in_step: u32,
    requested: bool,
}

fn save_color_image_png(path: &std::path::Path, image: &egui::ColorImage) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::File::create(path)?;
    let w = std::io::BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, image.size[0] as u32, image.size[1] as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(std::io::Error::other)?;
    let raw: Vec<u8> = image
        .pixels
        .iter()
        .flat_map(|c| c.to_srgba_unmultiplied())
        .collect();
    writer.write_image_data(&raw).map_err(std::io::Error::other)
}

struct HotkeyDeps {
    config: Arc<Mutex<JimpeeConfig>>,
    engine: Arc<Mutex<AudioEngine>>,
    soundboard: Arc<SoundboardPlayer>,
    clip_recorder: Arc<ClipRecorder>,
    clips_bg_queue: Arc<Mutex<Vec<ClipsBgMsg>>>,
    dirty: Arc<AtomicBool>,
    audio_sync_pending: Arc<AtomicBool>,
    engine_restart_pending: Arc<AtomicBool>,
    vol_sync_pending: Arc<AtomicBool>,
    window_hidden: Arc<AtomicBool>,
    window_minimized: Arc<AtomicBool>,
    ctx: egui::Context,
}

struct JimpeeApp {
    config: Arc<Mutex<JimpeeConfig>>,
    engine: Arc<Mutex<AudioEngine>>,
    soundboard: Arc<SoundboardPlayer>,
    studio_preview: Arc<StudioPreviewPlayer>,
    studio_recorder: Option<StudioLoopbackRecorder>,
    clip_recorder: Arc<ClipRecorder>,
    clip_video_player: Option<ClipVideoPlayer>,
    clip_video_frame_seq: u64,
    clip_video_seg_end: f32,
    clip_video_had_frame: bool,
    clip_seek_gen: Arc<AtomicU64>,
    clip_audio_mix_gen: Arc<AtomicU64>,
    clip_seek_slot: Arc<Mutex<Option<(String, f32, u64)>>>,
    clip_seek_tx: Option<mpsc::SyncSender<()>>,
    hotkeys: Option<GlobalHotkeyManager>,
    tray: TrayController,

    active_category: AppCategory,
    active_tab: ActiveTab,
    soundboard_tab: SoundboardTab,
    capture_seq: Option<CaptureSequence>,
    devices: Vec<AudioDeviceInfo>,
    sessions: Vec<AudioSessionInfo>,
    shared_sessions: Arc<Mutex<Vec<AudioSessionInfo>>>,
    shared_sessions_gen: Arc<AtomicU64>,
    sessions_gen: u64,
    session_refresh_req: Arc<AtomicBool>,
    vol_sync_pending: Arc<AtomicBool>,
    audio_sync_pending: Arc<AtomicBool>,
    engine_restart_pending: Arc<AtomicBool>,
    bg_busy: Arc<AtomicBool>,
    bg_result: Arc<Mutex<Option<BgTaskResult>>>,
    device_refresh: Arc<Mutex<Option<DeviceRefresh>>>,
    diag_bg_result: Arc<Mutex<Option<DiagnosticSnapshot>>>,
    bug_submit_bg_result: Arc<Mutex<Option<BugReportSubmitResult>>>,
    native_drag_busy: Arc<AtomicBool>,
    picked_sound_paths: Arc<Mutex<Vec<String>>>,
    studio_bg_queue: Arc<Mutex<Vec<StudioBgMsg>>>,
    clips_bg_queue: Arc<Mutex<Vec<ClipsBgMsg>>>,
    update_bg_queue: Arc<Mutex<Vec<UpdateBgMsg>>>,
    presets: Vec<EqPreset>,
    driver_status: DriverStatus,
    apo_status: MicApoStatus,
    studio_tools: StudioToolsStatus,
    meters: MeterSnapshot,
    sb_runtime: SoundboardRuntimeState,
    studio_preview_state: StudioPreviewState,
    clips_runtime: ClipsRuntimeState,

    mixer_ui: MixerUiState,
    mic_ui: MicUiState,
    soundboard_ui: SoundboardUiState,
    studio_ui: StudioUiState,
    clips_ui: ClipsUiState,
    updater_ui: UpdaterUiState,
    bug_report_ui: BugReportUiState,
    setup_ui: SetupUiState,
    channel_eq_states: HashMap<ChannelId, EqUiState>,

    show_setup: bool,
    show_settings: bool,
    show_bug_report: bool,
    driver_feedback: String,
    window_hidden: Arc<AtomicBool>,
    window_minimized: Arc<AtomicBool>,
    main_hwnd: Arc<AtomicIsize>,
    pending_tray_actions: Arc<Mutex<Vec<TrayAction>>>,
    quitting: Arc<AtomicBool>,

    last_save_request: Option<Instant>,
    hotkey_dirty: Arc<AtomicBool>,
}

impl JimpeeApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        capture_dir: Option<std::path::PathBuf>,
        force_setup: bool,
        single_instance: Option<SingleInstanceGuard>,
    ) -> Self {
        let preview_mode = capture_dir.is_some();
        log::info!("[startup] 1. applying theme");
        apply_jimpee_theme(&cc.egui_ctx);

        log::info!("[startup] 2. loading config");
        let initial_config = load_config();
        log::info!("[startup] 3. starting audio engine");
        let mut engine = AudioEngine::new(initial_config.clone());
        if !preview_mode {
            engine.start();
        }

        log::info!("[startup] 4. syncing session volumes");
        let vmap = engine.virtual_endpoint_map();
        if !preview_mode {
            sync_session_volumes(&initial_config, &vmap);
        }

        log::info!("[startup] 5. listing devices & sessions");
        let devices = list_audio_devices();
        let sessions = list_audio_sessions(&initial_config.app_routes, &vmap);
        let driver_status = check_driver_status(&initial_config);
        let apo_status = check_mic_apo_status(false);
        let mut presets = built_in_presets();
        presets.extend(initial_config.custom_presets.clone());

        log::info!(
            "[startup] 6. starting soundboard, hotkeys & tray ({} devices, {} sessions)",
            devices.len(),
            sessions.len()
        );
        let monitor_dev_id = initial_config
            .channels
            .get(&ChannelId::Master)
            .and_then(|c| c.device_id.clone());
        let mic_dev_id = initial_config
            .channels
            .get(&ChannelId::Mic)
            .and_then(|c| c.device_id.clone());
        let soundboard = Arc::new(SoundboardPlayer::start(
            &initial_config.soundboard,
            monitor_dev_id.clone(),
        ));
        let studio_preview = Arc::new(StudioPreviewPlayer::start(monitor_dev_id.clone()));
        let mut init_clips_cfg = initial_config.clips.clone();
        if preview_mode {
            init_clips_cfg.enabled = false;
        }
        let clip_recorder = Arc::new(ClipRecorder::new(
            &init_clips_cfg,
            monitor_dev_id,
            mic_dev_id,
        ));
        let studio_tools = check_studio_tools();
        let clips_bg_queue: Arc<Mutex<Vec<ClipsBgMsg>>> = Arc::new(Mutex::new(Vec::new()));
        // Populate saved Clips gallery asynchronously on startup
        {
            let cq = clips_bg_queue.clone();
            let out_dir_cfg = initial_config.clips.output_dir.clone();
            let ctx_c = cc.egui_ctx.clone();
            let _ = std::thread::Builder::new()
                .name("jimpee-clips-scan".into())
                .spawn(move || {
                    let list = list_saved_clips(&out_dir_cfg);
                    cq.lock().push(ClipsBgMsg::GalleryLoaded(list));
                    ctx_c.request_repaint();
                });
        }
        let config_arc = Arc::new(Mutex::new(initial_config));
        let engine_arc = Arc::new(Mutex::new(engine));
        let hotkey_dirty = Arc::new(AtomicBool::new(false));
        let window_hidden = Arc::new(AtomicBool::new(false));
        let window_minimized = Arc::new(AtomicBool::new(false));
        let vol_sync_pending = Arc::new(AtomicBool::new(false));
        let audio_sync_pending = Arc::new(AtomicBool::new(false));
        let engine_restart_pending = Arc::new(AtomicBool::new(false));
        let hotkeys = if preview_mode {
            None
        } else {
            Some(Self::spawn_hotkeys(HotkeyDeps {
                config: config_arc.clone(),
                engine: engine_arc.clone(),
                soundboard: soundboard.clone(),
                clip_recorder: clip_recorder.clone(),
                clips_bg_queue: clips_bg_queue.clone(),
                dirty: hotkey_dirty.clone(),
                audio_sync_pending: audio_sync_pending.clone(),
                engine_restart_pending: engine_restart_pending.clone(),
                vol_sync_pending: vol_sync_pending.clone(),
                window_hidden: window_hidden.clone(),
                window_minimized: window_minimized.clone(),
                ctx: cc.egui_ctx.clone(),
            }))
        };

        let mut tray = TrayController::new();
        if preview_mode {
            tray.remove();
        }
        let quitting = Arc::new(AtomicBool::new(false));
        let shared_sessions = Arc::new(Mutex::new(sessions.clone()));
        let shared_sessions_gen = Arc::new(AtomicU64::new(0));
        let session_refresh_req = Arc::new(AtomicBool::new(false));
        let bg_busy = Arc::new(AtomicBool::new(false));
        let bg_result: Arc<Mutex<Option<BgTaskResult>>> = Arc::new(Mutex::new(None));
        let diag_bg_result: Arc<Mutex<Option<DiagnosticSnapshot>>> = Arc::new(Mutex::new(None));
        let bug_submit_bg_result: Arc<Mutex<Option<BugReportSubmitResult>>> =
            Arc::new(Mutex::new(None));
        let native_drag_busy = Arc::new(AtomicBool::new(false));
        if !preview_mode {
            spawn_auto_reattach_apo(
                config_arc.clone(),
                engine_arc.clone(),
                bg_busy.clone(),
                bg_result.clone(),
                session_refresh_req.clone(),
                cc.egui_ctx.clone(),
            );
        }
        let picked_sound_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let studio_bg_queue: Arc<Mutex<Vec<StudioBgMsg>>> = Arc::new(Mutex::new(Vec::new()));
        let update_bg_queue: Arc<Mutex<Vec<UpdateBgMsg>>> = Arc::new(Mutex::new(Vec::new()));
        let mut studio_ui = StudioUiState::default();
        if saved_cookies_txt_path().exists() {
            studio_ui.cookies_file_loaded = true;
            studio_ui.cookies_browser = "file".into();
        }
        let updater_ui = UpdaterUiState::default();
        let (show_setup, setup_ui) = {
            let cfg = config_arc.lock();
            let should_show = !preview_mode && (force_setup || !cfg.setup_completed);
            let ui_state = SetupUiState::from_config(
                &cfg,
                &devices,
                updater_ui.start_with_windows,
                cfg.setup_completed,
            );
            (should_show, ui_state)
        };

        // Query Start-with-Windows state asynchronously (respects user's choice instead of forcing ON every launch)
        if !preview_mode {
            let uq = update_bg_queue.clone();
            let ctx_u = cc.egui_ctx.clone();
            let hid_u = window_hidden.clone();
            let min_u = window_minimized.clone();
            let _ = std::thread::Builder::new()
                .name("jimpee-startup-reg-check".into())
                .spawn(move || {
                    let enabled = is_start_with_windows_enabled();
                    uq.lock().push(UpdateBgMsg::StartWithWindowsStatus(enabled));
                    wake_ui_if_visible(&ctx_u, &hid_u, &min_u);
                });
        }

        // Silent background GitHub update check 2s after startup (zero startup latency)
        if !preview_mode {
            let uq = update_bg_queue.clone();
            let ctx_u = cc.egui_ctx.clone();
            let hid_u = window_hidden.clone();
            let min_u = window_minimized.clone();
            let _ = std::thread::Builder::new()
                .name("jimpee-auto-update-check".into())
                .spawn(move || {
                    std::thread::sleep(Duration::from_secs(2));
                    let res = check_for_updates(GITHUB_REPO, CURRENT_VERSION);
                    uq.lock().push(UpdateBgMsg::CheckDone(res));
                    wake_ui_if_visible(&ctx_u, &hid_u, &min_u);
                });
        }

        // Background worker 1: sessions, per-app outputs, new-app volumes and device hot-plug
        // (slower while hidden in the tray, but never paused: apps launched then must obey the mixer)
        let device_refresh = Arc::new(Mutex::new(None));
        RoutingWorker {
            config: config_arc.clone(),
            engine: engine_arc.clone(),
            sessions: shared_sessions.clone(),
            sessions_gen: shared_sessions_gen.clone(),
            device_refresh: device_refresh.clone(),
            refresh_req: session_refresh_req.clone(),
            engine_restart_pending: engine_restart_pending.clone(),
            bg_busy: bg_busy.clone(),
            quitting: quitting.clone(),
            window_hidden: window_hidden.clone(),
            window_minimized: window_minimized.clone(),
            ctx: cc.egui_ctx.clone(),
            manage_apps: !preview_mode,
        }
        .spawn(devices.clone());

        let main_hwnd = Arc::new(AtomicIsize::new(find_process_main_hwnd("JIMPEE")));
        let pending_tray_actions: Arc<Mutex<Vec<TrayAction>>> = Arc::new(Mutex::new(Vec::new()));
        let tray_ids = tray.action_ids();

        // Background worker 2: coalesced WASAPI volume/engine sync + exclusive Win32 tray/single-instance wake
        // (0% GPU when hidden/minimized; directly restores hidden HWND because Windows drops WM_PAINT on SW_HIDE)
        {
            let cfg_bg = config_arc.clone();
            let eng_bg = engine_arc.clone();
            let sb_bg = soundboard.clone();
            let sp_bg = studio_preview.clone();
            let cr_bg = clip_recorder.clone();
            let sync_bg = vol_sync_pending.clone();
            let audio_sync_bg = audio_sync_pending.clone();
            let restart_bg = engine_restart_pending.clone();
            let req_sess_bg = session_refresh_req.clone();
            let quit_bg = quitting.clone();
            let hidden_bg = window_hidden.clone();
            let min_bg = window_minimized.clone();
            let hwnd_bg = main_hwnd.clone();
            let tray_q_bg = pending_tray_actions.clone();
            let ctx_bg = cc.egui_ctx.clone();
            let _ = std::thread::Builder::new()
                .name("jimpee-vol-tray-worker".into())
                .spawn(move || {
                    while !quit_bg.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(40));

                        let mut actions = tray_ids.poll_actions();
                        if let Some(guard) = &single_instance {
                            if guard.poll_wake_signal() {
                                actions.push(TrayAction::ShowWindow);
                            }
                        }

                        if !actions.is_empty() {
                            let mut hwnd = hwnd_bg.load(Ordering::Acquire);
                            if hwnd == 0 {
                                hwnd = find_process_main_hwnd("JIMPEE");
                                if hwnd != 0 {
                                    hwnd_bg.store(hwnd, Ordering::Release);
                                }
                            }

                            for act in actions {
                                match act {
                                    TrayAction::ShowWindow => {
                                        hidden_bg.store(false, Ordering::Release);
                                        min_bg.store(false, Ordering::Release);
                                        req_sess_bg.store(true, Ordering::Release);
                                        restore_and_focus_window(hwnd);
                                        tray_q_bg.lock().push(TrayAction::ShowWindow);
                                        ctx_bg.request_repaint();
                                    }
                                    TrayAction::Quit => {
                                        quit_bg.store(true, Ordering::Release);
                                        hidden_bg.store(false, Ordering::Release);
                                        tray_q_bg.lock().push(TrayAction::Quit);
                                        post_close_window(hwnd);
                                        ctx_bg.request_repaint();
                                        // Fallback exit ONLY if UI thread fails to handle WM_CLOSE within 1.2s;
                                        // still tears down ffmpeg/audio cleanly so no child process leaks.
                                        let cfg_exit = cfg_bg.clone();
                                        let eng_exit = eng_bg.clone();
                                        let sb_exit = sb_bg.clone();
                                        let sp_exit = sp_bg.clone();
                                        let cr_exit = cr_bg.clone();
                                        std::thread::spawn(move || {
                                            std::thread::sleep(Duration::from_millis(1200));
                                            let c = cfg_exit.lock().clone();
                                            save_config_serialized(&c);
                                            sb_exit.signal_stop();
                                            sp_exit.signal_stop();
                                            cr_exit.signal_stop();
                                            if let Some(eng) = eng_exit.try_lock() {
                                                eng.signal_stop();
                                            }
                                            let t0 = Instant::now();
                                            while cr_exit.runtime_state().running
                                                && t0.elapsed() < Duration::from_millis(750)
                                            {
                                                std::thread::sleep(Duration::from_millis(25));
                                            }
                                            std::process::exit(0);
                                        });
                                        return;
                                    }
                                    TrayAction::ToggleMicMute
                                    | TrayAction::ToggleMasterMute
                                    | TrayAction::ToggleStreamerMode => {
                                        if hidden_bg.load(Ordering::Acquire) {
                                            let mut need_restart = false;
                                            let cfg_snap = {
                                                let mut cfg = cfg_bg.lock();
                                                match act {
                                                    TrayAction::ToggleMicMute => {
                                                        if let Some(c) =
                                                            cfg.channels.get_mut(&ChannelId::Mic)
                                                        {
                                                            c.muted = !c.muted;
                                                        }
                                                    }
                                                    TrayAction::ToggleMasterMute => {
                                                        if let Some(c) =
                                                            cfg.channels.get_mut(&ChannelId::Master)
                                                        {
                                                            c.muted = !c.muted;
                                                        }
                                                    }
                                                    TrayAction::ToggleStreamerMode => {
                                                        cfg.streamer_mode.enabled =
                                                            !cfg.streamer_mode.enabled;
                                                        need_restart = true;
                                                    }
                                                    _ => {}
                                                }
                                                cfg.clone()
                                            };
                                            if need_restart {
                                                restart_bg.store(true, Ordering::Release);
                                            } else {
                                                audio_sync_bg.store(true, Ordering::Release);
                                            }
                                            sync_bg.store(true, Ordering::Release);
                                            save_config_serialized(&cfg_snap);
                                        } else {
                                            tray_q_bg.lock().push(act);
                                            wake_ui_if_visible(&ctx_bg, &hidden_bg, &min_bg);
                                        }
                                    }
                                }
                            }
                        }

                        // Guaranteed delivery of engine restarts (e.g. Streamer Mode via hotkey or hidden tray)
                        if restart_bg.swap(false, Ordering::AcqRel) {
                            let cfg_snap = cfg_bg.lock().clone();
                            let mut eng = eng_bg.lock();
                            eng.update_config(cfg_snap);
                            eng.start();
                            drop(eng);
                            audio_sync_bg.store(false, Ordering::Release);
                            sync_bg.store(true, Ordering::Release);
                            req_sess_bg.store(true, Ordering::Release);
                            wake_ui_if_visible(&ctx_bg, &hidden_bg, &min_bg);
                        } else if audio_sync_bg.swap(false, Ordering::AcqRel) {
                            let cfg_snap = cfg_bg.lock().clone();
                            if let Some(eng) = eng_bg.try_lock() {
                                eng.update_config(cfg_snap);
                            } else {
                                audio_sync_bg.store(true, Ordering::Release);
                            }
                        }

                        if sync_bg.swap(false, Ordering::AcqRel) {
                            let cfg_snap = cfg_bg.lock().clone();
                            let vmap = match eng_bg.try_lock() {
                                Some(e) => e.virtual_endpoint_map(),
                                None => {
                                    sync_bg.store(true, Ordering::Release);
                                    continue;
                                }
                            };
                            sync_session_volumes(&cfg_snap, &vmap);
                        }
                    }
                });
        }

        log::info!("[startup] 7. JimpeeApp::new complete");

        let mut channel_eq_states = HashMap::new();
        for ch in ChannelId::PLAYBACK_CHANNELS {
            channel_eq_states.insert(ch, EqUiState::default());
        }

        Self {
            config: config_arc,
            engine: engine_arc,
            soundboard,
            studio_preview,
            studio_recorder: None,
            clip_recorder,
            clip_video_player: None,
            clip_video_frame_seq: 0,
            clip_video_seg_end: 0.0,
            clip_video_had_frame: false,
            clip_seek_gen: Arc::new(AtomicU64::new(0)),
            clip_audio_mix_gen: Arc::new(AtomicU64::new(0)),
            clip_seek_slot: Arc::new(Mutex::new(None)),
            clip_seek_tx: None,
            hotkeys,
            tray,
            active_category: AppCategory::Audio,
            active_tab: ActiveTab::Mixer,
            soundboard_tab: SoundboardTab::Pads,
            capture_seq: capture_dir.map(|out_dir| CaptureSequence {
                out_dir,
                step: 0,
                frames_in_step: 0,
                requested: false,
            }),
            devices,
            sessions,
            shared_sessions,
            shared_sessions_gen,
            sessions_gen: 0,
            session_refresh_req,
            vol_sync_pending,
            audio_sync_pending,
            engine_restart_pending,
            bg_busy,
            bg_result,
            device_refresh,
            diag_bg_result,
            bug_submit_bg_result,
            native_drag_busy,
            picked_sound_paths,
            studio_bg_queue,
            clips_bg_queue,
            update_bg_queue,
            presets,
            driver_status,
            apo_status,
            studio_tools,
            meters: MeterSnapshot::default(),
            sb_runtime: SoundboardRuntimeState::default(),
            studio_preview_state: StudioPreviewState::default(),
            clips_runtime: ClipsRuntimeState::default(),
            mixer_ui: MixerUiState::default(),
            mic_ui: MicUiState::default(),
            soundboard_ui: SoundboardUiState::default(),
            studio_ui,
            clips_ui: ClipsUiState::default(),
            updater_ui,
            bug_report_ui: BugReportUiState::default(),
            setup_ui,
            channel_eq_states,
            show_setup,
            show_settings: false,
            show_bug_report: false,
            driver_feedback: String::new(),
            window_hidden,
            window_minimized,
            main_hwnd,
            pending_tray_actions,
            quitting,
            last_save_request: None,
            hotkey_dirty,
        }
    }

    fn spawn_hotkeys(deps: HotkeyDeps) -> GlobalHotkeyManager {
        let HotkeyDeps {
            config,
            engine,
            soundboard,
            clip_recorder,
            clips_bg_queue,
            dirty,
            audio_sync_pending,
            engine_restart_pending,
            vol_sync_pending,
            window_hidden,
            window_minimized,
            ctx,
        } = deps;
        let (hk_cfg, sb_cfg, clips_cfg) = {
            let c = config.lock();
            (c.hotkeys.clone(), c.soundboard.clone(), c.clips.clone())
        };
        let gate = clip_recorder.hotkey_gate();
        GlobalHotkeyManager::start(hk_cfg, sb_cfg, clips_cfg, gate, move |action| {
            match action {
                HotkeyAction::StopSoundboard => {
                    soundboard.stop_all();
                    wake_ui_if_visible(&ctx, &window_hidden, &window_minimized);
                    return;
                }
                HotkeyAction::SaveReplayClip => {
                    let rec = clip_recorder.clone();
                    let cq = clips_bg_queue.clone();
                    let ctx_c = ctx.clone();
                    let hid_c = window_hidden.clone();
                    let min_c = window_minimized.clone();
                    let _ = std::thread::Builder::new()
                        .name("jimpee-hotkey-save-clip".into())
                        .spawn(move || {
                            match rec.save_replay() {
                                Ok(info) => cq.lock().push(ClipsBgMsg::ClipSaved(info)),
                                Err(e) => cq.lock().push(ClipsBgMsg::Error(e)),
                            }
                            wake_ui_if_visible(&ctx_c, &hid_c, &min_c);
                        });
                    return;
                }
                HotkeyAction::ClipBookmark => {
                    let rec = clip_recorder.clone();
                    let cq = clips_bg_queue.clone();
                    let ctx_c = ctx.clone();
                    let hid_c = window_hidden.clone();
                    let min_c = window_minimized.clone();
                    let _ = std::thread::Builder::new()
                        .name("jimpee-hotkey-clip-bookmark".into())
                        .spawn(move || {
                            match rec.add_bookmark(None) {
                                Ok(bm) => {
                                    let lbl = if bm.label.is_empty() {
                                        "Highlight".to_string()
                                    } else {
                                        bm.label
                                    };
                                    cq.lock().push(ClipsBgMsg::Status(format!(
                                        "★ Bookmark '{lbl}' dropped at {:.1}s!",
                                        bm.time_sec
                                    )));
                                }
                                Err(e) => cq.lock().push(ClipsBgMsg::Error(e)),
                            }
                            wake_ui_if_visible(&ctx_c, &hid_c, &min_c);
                        });
                    return;
                }
                HotkeyAction::PlaySoundClip(clip_id) => {
                    let clip = config
                        .lock()
                        .soundboard
                        .clips
                        .iter()
                        .find(|c| c.id == clip_id)
                        .cloned();
                    if let Some(c) = clip {
                        soundboard.play_clip(c);
                        wake_ui_if_visible(&ctx, &window_hidden, &window_minimized);
                    }
                    return;
                }
                _ => {}
            }

            let mut need_restart = false;
            let mut cfg = config.lock();
            match action {
                HotkeyAction::ChatMixGame => cfg.chatmix = (cfg.chatmix - 0.1).clamp(-1.0, 1.0),
                HotkeyAction::ChatMixChat => cfg.chatmix = (cfg.chatmix + 0.1).clamp(-1.0, 1.0),
                HotkeyAction::MicMute => {
                    if let Some(ch) = cfg.channels.get_mut(&ChannelId::Mic) {
                        ch.muted = !ch.muted;
                    }
                }
                HotkeyAction::MasterMute => {
                    if let Some(ch) = cfg.channels.get_mut(&ChannelId::Master) {
                        ch.muted = !ch.muted;
                    }
                }
                HotkeyAction::StreamerModeToggle => {
                    cfg.streamer_mode.enabled = !cfg.streamer_mode.enabled;
                    need_restart = true;
                }
                HotkeyAction::StopSoundboard
                | HotkeyAction::SaveReplayClip
                | HotkeyAction::ClipBookmark
                | HotkeyAction::PlaySoundClip(_) => {}
            }
            let snap = cfg.clone();
            drop(cfg);

            save_config_serialized(&snap);
            if need_restart {
                engine_restart_pending.store(true, Ordering::Release);
            } else if let Some(eng) = engine.try_lock() {
                eng.update_config(snap.clone());
                let vmap = eng.virtual_endpoint_map();
                drop(eng);
                sync_session_volumes(&snap, &vmap);
            } else {
                audio_sync_pending.store(true, Ordering::Release);
                vol_sync_pending.store(true, Ordering::Release);
            }
            dirty.store(true, Ordering::Relaxed);
            wake_ui_if_visible(&ctx, &window_hidden, &window_minimized);
        })
    }

    fn reload_hotkeys(&mut self, ctx: &egui::Context) {
        if let Some(mut old) = self.hotkeys.take() {
            old.stop();
        }
        self.hotkeys = Some(Self::spawn_hotkeys(HotkeyDeps {
            config: self.config.clone(),
            engine: self.engine.clone(),
            soundboard: self.soundboard.clone(),
            clip_recorder: self.clip_recorder.clone(),
            clips_bg_queue: self.clips_bg_queue.clone(),
            dirty: self.hotkey_dirty.clone(),
            audio_sync_pending: self.audio_sync_pending.clone(),
            engine_restart_pending: self.engine_restart_pending.clone(),
            vol_sync_pending: self.vol_sync_pending.clone(),
            window_hidden: self.window_hidden.clone(),
            window_minimized: self.window_minimized.clone(),
            ctx: ctx.clone(),
        }));
    }

    fn stop_clip_video_player_async(&mut self) {
        self.clip_video_had_frame = false;
        self.clip_video_seg_end = 0.0;
        if let Some(vp) = self.clip_video_player.take() {
            let _ = std::thread::Builder::new()
                .name("jimpee-clip-vp-drop".into())
                .spawn(move || drop(vp));
        }
    }

    fn save_editor_sidecar_async(&mut self) {
        let Some(ed) = self.clips_ui.editor.as_ref() else {
            return;
        };
        let path = ed.media.path.clone();
        let meta = ed.build_sidecar();
        if let Some(card) = self.clips_ui.clips.iter_mut().find(|c| c.path == path) {
            card.bookmarks = meta.bookmarks.clone();
            card.has_separate_tracks = meta.has_separate_tracks;
        }
        let _ = std::thread::Builder::new()
            .name("jimpee-clip-sidecar-save".into())
            .spawn(move || {
                if let Err(e) = save_clip_sidecar(&path, &meta) {
                    log::debug!("Clip sidecar auto-save skipped for {path}: {e}");
                }
            });
    }

    fn request_nle_preview_audio(&mut self, ctx: &egui::Context) {
        let Some(ed) = self.clips_ui.editor.as_mut() else {
            return;
        };
        let gen_id = self.clip_audio_mix_gen.fetch_add(1, Ordering::Relaxed) + 1;
        ed.audio_mix_rendering = true;
        let path = ed.media.path.clone();
        let project = ed.nle.clone();
        let has_sep = ed.has_separate_tracks;
        let gen_ref = self.clip_audio_mix_gen.clone();
        let cq = self.clips_bg_queue.clone();
        let ctx_c = ctx.clone();
        let hid_c = self.window_hidden.clone();
        let min_c = self.window_minimized.clone();
        let _ = std::thread::Builder::new()
            .name("jimpee-nle-preview-audio".into())
            .spawn(move || {
                if gen_ref.load(Ordering::Relaxed) != gen_id {
                    return;
                }
                match render_nle_preview_audio(&path, &project, has_sep) {
                    Ok((samples, _dur)) => {
                        if gen_ref.load(Ordering::Relaxed) == gen_id {
                            cq.lock()
                                .push(ClipsBgMsg::PreviewAudioRendered { gen_id, samples });
                            wake_ui_if_visible(&ctx_c, &hid_c, &min_c);
                        }
                    }
                    Err(e) => {
                        log::debug!("NLE preview audio render fallback: {e}");
                        if gen_ref.load(Ordering::Relaxed) == gen_id {
                            cq.lock().push(ClipsBgMsg::PreviewAudioFailed { gen_id });
                            wake_ui_if_visible(&ctx_c, &hid_c, &min_c);
                        }
                    }
                }
            });
    }

    fn start_editor_playback_from(&mut self, from_sec: f32, wrap_if_at_end: bool) -> bool {
        let Some(ed) = self.clips_ui.editor.as_mut() else {
            return false;
        };
        let target_t = ed.nle.next_kept_time(from_sec).or_else(|| {
            if wrap_if_at_end {
                ed.nle.next_kept_time(0.0)
            } else {
                None
            }
        });
        let Some(start_t) = target_t else {
            ed.is_playing = false;
            self.stop_clip_video_player_async();
            self.studio_preview.stop();
            return false;
        };

        let seg_end = ed
            .nle
            .segments
            .iter()
            .find(|s| s.enabled && start_t >= s.start_sec && start_t < s.end_sec)
            .or_else(|| {
                ed.nle
                    .segments
                    .iter()
                    .find(|s| s.enabled && start_t >= s.start_sec - 1e-4 && start_t < s.end_sec)
            })
            .map(|s| s.end_sec)
            .unwrap_or(ed.media.duration_sec.max(start_t + 0.1));

        let path = ed.media.path.clone();
        let name = ed.media.name.clone();
        let dur = ed.media.duration_sec;
        let audio = ed.preview_audio_48k.clone();
        ed.playhead_sec = start_t;
        ed.is_playing = true;
        if let Some(si) = ed.segment_at_time(start_t) {
            ed.selected_seg = si;
        }

        self.stop_clip_video_player_async();
        self.studio_preview.stop();
        self.clip_video_frame_seq = 0;
        self.clip_video_seg_end = seg_end;
        self.clip_video_had_frame = false;
        self.clip_video_player = Some(ClipVideoPlayer::start(path.clone(), start_t, seg_end));

        if !audio.is_empty() {
            let mon_dev = self
                .config
                .lock()
                .channels
                .get(&ChannelId::Master)
                .and_then(|c| c.device_id.clone());
            let pseudo_media = LoadedStudioMedia {
                title: name,
                source_path: path,
                has_video: true,
                duration_sec: dur,
                samples_48k: audio,
                waveform_peaks: Vec::new(),
            };
            let p = StudioEditParams {
                start_sec: start_t,
                end_sec: seg_end,
                normalize: false,
                fade_in_ms: 0.0,
                fade_out_ms: 0.0,
                ..Default::default()
            };
            self.studio_preview
                .play_selection(&pseudo_media, &p, mon_dev);
        }
        true
    }

    fn enqueue_clip_seek(&mut self, ctx: &egui::Context, path: String, t: f32) {
        let gen_id = self.clip_seek_gen.fetch_add(1, Ordering::Relaxed) + 1;
        *self.clip_seek_slot.lock() = Some((path, t, gen_id));
        if self.clip_seek_tx.is_none() {
            let (tx, rx) = mpsc::sync_channel::<()>(1);
            let slot = self.clip_seek_slot.clone();
            let gen_ref = self.clip_seek_gen.clone();
            let cq = self.clips_bg_queue.clone();
            let ctx_c = ctx.clone();
            let hid_c = self.window_hidden.clone();
            let min_c = self.window_minimized.clone();
            let _ = std::thread::Builder::new()
                .name("jimpee-clip-seek-worker".into())
                .spawn(move || {
                    while rx.recv().is_ok() {
                        loop {
                            let req = slot.lock().take();
                            let Some((p, seek_t, g)) = req else {
                                break;
                            };
                            if gen_ref.load(Ordering::Relaxed) != g {
                                continue;
                            }
                            if let Ok(frame) = extract_preview_frame_rgb(&p, seek_t) {
                                if gen_ref.load(Ordering::Relaxed) == g {
                                    cq.lock()
                                        .push(ClipsBgMsg::PreviewFrame { gen_id: g, frame });
                                    wake_ui_if_visible(&ctx_c, &hid_c, &min_c);
                                }
                            }
                        }
                    }
                });
            self.clip_seek_tx = Some(tx);
        }
        if let Some(tx) = &self.clip_seek_tx {
            let _ = tx.try_send(());
        }
    }

    fn request_diagnostics_refresh(&mut self, ctx: &egui::Context) {
        if self.bug_report_ui.loading_diag {
            return;
        }
        self.bug_report_ui.loading_diag = true;
        let cfg_snap = self.config.lock().clone();
        let devices = self.devices.clone();
        let driver_status = self.driver_status.clone();
        let apo_status = self.apo_status.clone();
        let slot = self.diag_bg_result.clone();
        let ctx_c = ctx.clone();
        let hid_c = self.window_hidden.clone();
        let min_c = self.window_minimized.clone();
        let _ = std::thread::Builder::new()
            .name("jimpee-diag-collect".into())
            .spawn(move || {
                let diag = collect_diagnostics(&cfg_snap, &devices, &driver_status, &apo_status);
                *slot.lock() = Some(diag);
                wake_ui_if_visible(&ctx_c, &hid_c, &min_c);
            });
    }

    fn request_studio_tools_check(&self, ctx: &egui::Context) {
        let q = self.studio_bg_queue.clone();
        let ctx_c = ctx.clone();
        let hid_c = self.window_hidden.clone();
        let min_c = self.window_minimized.clone();
        let _ = std::thread::Builder::new()
            .name("jimpee-tools-check".into())
            .spawn(move || {
                let st = check_studio_tools();
                q.lock().push(StudioBgMsg::ToolsChecked(st));
                wake_ui_if_visible(&ctx_c, &hid_c, &min_c);
            });
    }

    fn leave_media_playback_on_nav(&mut self, next_cat: AppCategory) {
        if self.active_category == AppCategory::Clips && next_cat != AppCategory::Clips {
            self.save_editor_sidecar_async();
            self.stop_clip_video_player_async();
            self.studio_preview.stop();
            self.clips_ui.show_settings = false;
            if let Some(ed) = &mut self.clips_ui.editor {
                ed.is_playing = false;
            }
        }
        if self.active_category == AppCategory::Soundboard && next_cat != AppCategory::Soundboard {
            self.studio_preview.stop();
        }
    }

    fn toggle_streamer_mode(&mut self, ctx: &egui::Context) {
        {
            let mut cfg = self.config.lock();
            cfg.streamer_mode.enabled = !cfg.streamer_mode.enabled;
        }
        self.sync_audio(ctx, true);
    }

    fn sync_clip_recorder(&mut self, restart_if_running: bool) {
        let (clips_cfg, desk_dev, mic_dev) = {
            let c = self.config.lock();
            (
                c.clips.clone(),
                c.channels
                    .get(&ChannelId::Master)
                    .and_then(|x| x.device_id.clone()),
                c.channels
                    .get(&ChannelId::Mic)
                    .and_then(|x| x.device_id.clone()),
            )
        };
        self.clip_recorder
            .update_config(&clips_cfg, desk_dev, mic_dev, restart_if_running);
        self.last_save_request = Some(Instant::now());
    }

    fn refresh_clips_gallery(&self, ctx: &egui::Context) {
        let cq = self.clips_bg_queue.clone();
        let out_dir = self.config.lock().clips.output_dir.clone();
        let ctx_c = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("jimpee-clips-refresh".into())
            .spawn(move || {
                let list = list_saved_clips(&out_dir);
                cq.lock().push(ClipsBgMsg::GalleryLoaded(list));
                ctx_c.request_repaint();
            });
    }

    fn import_sound_paths(&mut self, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        let mut added = false;
        {
            let mut cfg = self.config.lock();
            for p in paths {
                let path_obj = Path::new(&p);
                let ext = path_obj
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_lowercase())
                    .unwrap_or_default();
                if !matches!(ext.as_str(), "mp3" | "wav" | "ogg" | "flac" | "m4a" | "aac") {
                    continue;
                }
                if cfg
                    .soundboard
                    .clips
                    .iter()
                    .any(|c| c.path.eq_ignore_ascii_case(&p))
                {
                    continue;
                }
                let name = path_obj
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Sound Clip")
                    .to_string();
                let color_index = (cfg.soundboard.clips.len() % 6) as u8;
                let id = next_sound_clip_id();
                cfg.soundboard.clips.push(SoundClip {
                    id,
                    name,
                    path: p,
                    volume: 1.0,
                    hotkey: String::new(),
                    color_index,
                });
                added = true;
            }
        }
        if added {
            self.last_save_request = Some(Instant::now());
        }
    }

    fn sync_soundboard_settings(&self) {
        let cfg = self.config.lock();
        let mon_dev = cfg
            .channels
            .get(&ChannelId::Master)
            .and_then(|c| c.device_id.clone());
        self.soundboard.update_settings(&cfg.soundboard, mon_dev);
    }

    fn spawn_bg_task<F>(&mut self, ctx: &egui::Context, status_msg: &str, job: F)
    where
        F: FnOnce(Arc<Mutex<JimpeeConfig>>, Arc<Mutex<AudioEngine>>) -> BgTaskResult
            + Send
            + 'static,
    {
        if self.bg_busy.swap(true, Ordering::AcqRel) {
            self.driver_feedback = "An audio setup operation is already running...".into();
            return;
        }
        self.driver_feedback = status_msg.into();
        let cfg_arc = self.config.clone();
        let eng_arc = self.engine.clone();
        let busy = self.bg_busy.clone();
        let result_slot = self.bg_result.clone();
        let req_sess = self.session_refresh_req.clone();
        let ctx_clone = ctx.clone();

        let _ = std::thread::Builder::new()
            .name("jimpee-bg-task".into())
            .spawn(move || {
                let res = job(cfg_arc, eng_arc);
                *result_slot.lock() = Some(res);
                req_sess.store(true, Ordering::Release);
                busy.store(false, Ordering::Release);
                ctx_clone.request_repaint();
            });
    }

    fn poll_bg_result(&mut self) {
        if let Some(fresh) = self.device_refresh.lock().take() {
            self.devices = fresh.devices;
            self.driver_status = fresh.driver_status;
        }
        if let Some(res) = self.bg_result.lock().take() {
            if let Some(msg) = res.feedback {
                self.driver_feedback = msg;
            }
            if let Some(devs) = res.devices {
                self.devices = devs;
            }
            if let Some(ds) = res.driver_status {
                self.driver_status = ds;
            }
            if let Some(apo) = res.apo_status {
                self.apo_status = apo;
            }
        }
    }

    fn run_install_mic_apo(&mut self, ctx: &egui::Context) {
        let target_mic_id = self
            .config
            .lock()
            .channels
            .get(&ChannelId::Mic)
            .and_then(|c| c.device_id.clone())
            .or_else(|| default_physical_capture_device(&self.devices).map(|d| d.id));

        let Some(dev_id) = target_mic_id else {
            self.driver_feedback =
                "No physical microphone detected to attach Direct Mic APO.".into();
            return;
        };

        self.spawn_bg_task(
            ctx,
            "Installing Direct Mic APO (accept UAC prompt, please wait)...",
            move |cfg_arc, eng_arc| apo_attach_job(&dev_id, &cfg_arc, &eng_arc),
        );
    }

    fn run_uninstall_mic_apo(&mut self, ctx: &egui::Context) {
        self.spawn_bg_task(
            ctx,
            "Removing Direct Mic APO (accept UAC prompt)...",
            move |cfg_arc, eng_arc| match uninstall_mic_apo() {
                Ok(msg) => {
                    let devices = list_audio_devices();
                    let cfg = cfg_arc.lock().clone();
                    let driver_status = check_driver_status(&cfg);
                    let mut eng = eng_arc.lock();
                    eng.update_config(cfg.clone());
                    eng.start();
                    let vmap = eng.virtual_endpoint_map();
                    drop(eng);
                    sync_session_volumes(&cfg, &vmap);
                    let apo_status = check_mic_apo_status(false);
                    BgTaskResult {
                        feedback: Some(msg),
                        devices: Some(devices),
                        driver_status: Some(driver_status),
                        apo_status: Some(apo_status),
                    }
                }
                Err(e) => BgTaskResult {
                    feedback: Some(format!("APO uninstall: {e}")),
                    devices: None,
                    driver_status: None,
                    apo_status: None,
                },
            },
        );
    }

    fn run_install_virtual_drivers(&mut self, ctx: &egui::Context) {
        self.spawn_bg_task(
            ctx,
            "Installing virtual audio drivers (accept UAC prompt)...",
            move |cfg_arc, eng_arc| match install_virtual_drivers() {
                Ok(msg) => {
                    let devices = list_audio_devices();
                    let cfg = cfg_arc.lock().clone();
                    let driver_status = check_driver_status(&cfg);
                    let mut eng = eng_arc.lock();
                    eng.update_config(cfg.clone());
                    eng.start();
                    let vmap = eng.virtual_endpoint_map();
                    drop(eng);
                    sync_session_volumes(&cfg, &vmap);
                    BgTaskResult {
                        feedback: Some(msg),
                        devices: Some(devices),
                        driver_status: Some(driver_status),
                        apo_status: None,
                    }
                }
                Err(e) => BgTaskResult {
                    feedback: Some(format!("Driver setup: {e}")),
                    devices: None,
                    driver_status: None,
                    apo_status: None,
                },
            },
        );
    }

    fn run_install_clips_tools(&mut self, ctx: &egui::Context) {
        self.clips_ui.busy = true;
        self.clips_ui.error_msg.clear();
        self.clips_ui.status_msg = "Downloading portable FFmpeg (no admin required)...".into();
        let cq = self.clips_bg_queue.clone();
        let cfg_snap = self.config.lock().clone();
        let ctx_c = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("jimpee-clips-tools".into())
            .spawn(move || {
                match install_studio_tools(|m| {
                    cq.lock().push(ClipsBgMsg::Status(m));
                    ctx_c.request_repaint();
                }) {
                    Ok(st) => {
                        let desk = cfg_snap
                            .channels
                            .get(&ChannelId::Master)
                            .and_then(|c| c.device_id.clone());
                        let mic = cfg_snap
                            .channels
                            .get(&ChannelId::Mic)
                            .and_then(|c| c.device_id.clone());
                        let recorder = Arc::new(ClipRecorder::new(&cfg_snap.clips, desk, mic));
                        cq.lock().push(ClipsBgMsg::ToolsReady {
                            status: st,
                            recorder,
                            message: "FFmpeg ready! Toggle Instant Replay ON to start.".into(),
                        });
                    }
                    Err(e) => cq.lock().push(ClipsBgMsg::Error(e)),
                }
                ctx_c.request_repaint();
            });
    }

    fn apply_setup_wizard(&mut self, ctx: &egui::Context) {
        let output_to_set_default = if self.setup_ui.set_as_windows_default {
            self.setup_ui.selected_output_id.clone()
        } else {
            None
        };
        let apply_startup = if self.setup_ui.start_with_windows_touched {
            Some(self.setup_ui.start_with_windows)
        } else {
            None
        };

        let cfg_snap = {
            let mut cfg = self.config.lock();
            if let Some(master) = cfg.channels.get_mut(&ChannelId::Master) {
                master.device_id = self.setup_ui.selected_output_id.clone();
            }
            cfg.streamer_mode.personal_device_id = self.setup_ui.selected_output_id.clone();
            if let Some(mic) = cfg.channels.get_mut(&ChannelId::Mic) {
                mic.device_id = self.setup_ui.selected_mic_id.clone();
            }
            cfg.mic_dsp.ai_noise_cancel.enabled = self.setup_ui.mic_ai_nc_enabled;
            cfg.mic_dsp.noise_gate.enabled = self.setup_ui.mic_noise_gate_enabled;

            cfg.clips.enabled = self.setup_ui.clips_enabled;
            cfg.clips.buffer_seconds = self.setup_ui.clips_buffer_seconds;
            cfg.clips.max_height = self.setup_ui.clips_max_height;
            cfg.clips.fps = self.setup_ui.clips_fps;
            cfg.clips.quality = self.setup_ui.clips_quality.clone();
            cfg.clips.capture_mic_audio = self.setup_ui.clips_capture_mic;
            cfg.clips.separate_audio_tracks = self.setup_ui.clips_separate_tracks;
            cfg.clips.replay_mode = self.setup_ui.clips_replay_mode;
            let trimmed_hk = self.setup_ui.clips_save_hotkey.trim();
            if !trimmed_hk.is_empty() && parse_hotkey(trimmed_hk).is_some() {
                cfg.clips.save_hotkey = trimmed_hk.to_string();
            }

            cfg.minimize_to_tray = self.setup_ui.minimize_to_tray;
            cfg.streamer_mode.enabled = self.setup_ui.streamer_mode;
            cfg.hotkeys.enabled = self.setup_ui.hotkeys_enabled;
            cfg.setup_completed = true;
            cfg.clone()
        };

        spawn_save_config_serialized(cfg_snap);

        if let Some(dev_id) = output_to_set_default {
            let _ = std::thread::spawn(move || {
                if let Err(e) = audio_windows::set_default_audio_endpoint(&dev_id) {
                    log::warn!("Failed to switch Windows default output: {e}");
                }
            });
        }

        if let Some(enabled) = apply_startup {
            self.updater_ui.start_with_windows = enabled;
            let uq = self.update_bg_queue.clone();
            let ctx_u = ctx.clone();
            let _ = std::thread::Builder::new()
                .name("jimpee-startup-reg-set".into())
                .spawn(move || {
                    if let Err(e) = set_start_with_windows(enabled) {
                        let actual = is_start_with_windows_enabled();
                        uq.lock()
                            .push(UpdateBgMsg::StartWithWindowsError(e, actual));
                        ctx_u.request_repaint();
                    }
                });
        }

        self.sync_soundboard_settings();
        self.sync_clip_recorder(true);
        self.sync_audio(ctx, true);
        self.reload_hotkeys(ctx);
        self.show_setup = false;
        ctx.request_repaint();
    }

    fn skip_setup_wizard(&mut self, ctx: &egui::Context) {
        let mut restart_engine = false;
        let cfg_snap = {
            let mut cfg = self.config.lock();
            if let Some(mic) = cfg.channels.get_mut(&ChannelId::Mic) {
                if mic.device_id != self.setup_ui.original_mic_id {
                    mic.device_id = self.setup_ui.original_mic_id.clone();
                    restart_engine = true;
                }
            }
            cfg.setup_completed = true;
            cfg.clone()
        };
        spawn_save_config_serialized(cfg_snap);
        if restart_engine {
            self.sync_audio(ctx, true);
        }
        self.show_setup = false;
        ctx.request_repaint();
    }

    fn run_refresh_devices(&mut self, ctx: &egui::Context) {
        self.spawn_bg_task(
            ctx,
            "Refreshing audio devices...",
            move |cfg_arc, eng_arc| {
                let devices = list_audio_devices();
                let cfg = cfg_arc.lock().clone();
                let driver_status = check_driver_status(&cfg);
                let mut eng = eng_arc.lock();
                eng.update_config(cfg.clone());
                eng.start();
                let vmap = eng.virtual_endpoint_map();
                let live = eng.meter_snapshot().mic_apo_active;
                drop(eng);
                sync_session_volumes(&cfg, &vmap);
                let apo_status = check_mic_apo_status(live);
                BgTaskResult {
                    feedback: Some("Audio devices refreshed.".into()),
                    devices: Some(devices),
                    driver_status: Some(driver_status),
                    apo_status: Some(apo_status),
                }
            },
        );
    }

    fn sync_audio(&mut self, ctx: &egui::Context, restart_engine: bool) {
        let cfg = self.config.lock().clone();
        if restart_engine {
            self.driver_status = driver_status_from(&cfg, &self.devices, self.apo_status.installed);
            let eng_arc = self.engine.clone();
            let vol_sync = self.vol_sync_pending.clone();
            let req_sess = self.session_refresh_req.clone();
            let ctx_clone = ctx.clone();
            let _ = std::thread::Builder::new()
                .name("jimpee-engine-restart".into())
                .spawn(move || {
                    let mut eng = eng_arc.lock();
                    eng.update_config(cfg);
                    eng.start();
                    drop(eng);
                    vol_sync.store(true, Ordering::Release);
                    req_sess.store(true, Ordering::Release);
                    ctx_clone.request_repaint();
                });
        } else {
            if let Some(eng) = self.engine.try_lock() {
                eng.update_config(cfg);
            } else {
                self.audio_sync_pending.store(true, Ordering::Release);
            }
            self.vol_sync_pending.store(true, Ordering::Release);
        }
        self.last_save_request = Some(Instant::now());
    }

    fn flush_debounced_save(&mut self) {
        if let Some(ts) = self.last_save_request {
            if ts.elapsed() >= Duration::from_millis(250) {
                let cfg = self.config.lock().clone();
                spawn_save_config_serialized(cfg);
                self.last_save_request = None;
            }
        }
    }

    fn refresh_presets(&mut self) {
        let mut all = built_in_presets();
        all.extend(self.config.lock().custom_presets.clone());
        self.presets = all;
    }

    fn apply_preset_by_id(&mut self, ctx: &egui::Context, ch: ChannelId, preset_id: &str) {
        if let Some(preset) = self.presets.iter().find(|p| p.id == preset_id).cloned() {
            {
                let mut cfg = self.config.lock();
                if ch == ChannelId::Mic {
                    cfg.mic_dsp.eq = preset.eq;
                } else {
                    cfg.channel_dsp.entry(ch).or_default().eq = preset.eq;
                }
                cfg.channels.entry(ch).or_default().preset_name = preset.name;
            }
            self.sync_audio(ctx, false);
        }
    }

    fn save_custom_preset(&mut self, ctx: &egui::Context, ch: ChannelId, name: String) {
        let eq = {
            let cfg = self.config.lock();
            if ch == ChannelId::Mic {
                cfg.mic_dsp.eq.clone()
            } else {
                cfg.channel_dsp.get(&ch).cloned().unwrap_or_default().eq
            }
        };
        let id = format!(
            "custom_{}",
            name.to_lowercase()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect::<String>()
        );
        let preset = EqPreset {
            id: id.clone(),
            name: name.clone(),
            category: ch.label().to_lowercase(),
            built_in: false,
            eq,
        };
        let _ = save_preset_file(&preset);
        {
            let mut cfg = self.config.lock();
            cfg.custom_presets.retain(|p| p.id != id);
            cfg.custom_presets.push(preset);
            cfg.channels.entry(ch).or_default().preset_name = name;
        }
        self.refresh_presets();
        self.sync_audio(ctx, false);
    }

    fn process_tray_events(&mut self, ctx: &egui::Context) {
        // Tray events are polled exclusively by `jimpee-vol-tray-worker` (no two-thread race on global channels).
        let actions: Vec<TrayAction> = self.pending_tray_actions.lock().drain(..).collect();

        for act in actions {
            match act {
                TrayAction::ShowWindow => {
                    self.window_hidden.store(false, Ordering::Release);
                    self.window_minimized.store(false, Ordering::Release);
                    self.session_refresh_req.store(true, Ordering::Release);
                    let hwnd = self.main_hwnd.load(Ordering::Acquire);
                    if hwnd != 0 {
                        restore_and_focus_window(hwnd);
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayAction::ToggleMicMute => {
                    {
                        let mut cfg = self.config.lock();
                        if let Some(c) = cfg.channels.get_mut(&ChannelId::Mic) {
                            c.muted = !c.muted;
                        }
                    }
                    self.sync_audio(ctx, false);
                }
                TrayAction::ToggleMasterMute => {
                    {
                        let mut cfg = self.config.lock();
                        if let Some(c) = cfg.channels.get_mut(&ChannelId::Master) {
                            c.muted = !c.muted;
                        }
                    }
                    self.sync_audio(ctx, false);
                }
                TrayAction::ToggleStreamerMode => {
                    self.toggle_streamer_mode(ctx);
                }
                TrayAction::Quit => {
                    self.quit_immediately();
                }
            }
        }
    }

    fn quit_immediately(&mut self) -> ! {
        self.quitting.store(true, Ordering::Relaxed);
        // 1. Remove tray icon immediately so no ghost icon lingers in Windows taskbar
        self.tray.remove();
        // 2. Give apps placed on a virtual cable back to Windows before the engine goes silent
        let plan = self.engine.try_lock().map(|e| e.plan()).unwrap_or_default();
        release_apps_on_quit(&self.config, plan, self.devices.clone());
        // 3. Persist latest config & active NLE sidecar immediately via serialized writer
        let cfg = self.config.lock().clone();
        save_config_serialized(&cfg);
        if let Some(ed) = &self.clips_ui.editor {
            let _ = save_clip_sidecar(&ed.media.path, &ed.build_sidecar());
        }
        // 4. Stop active video preview & studio recorder so child ffmpeg processes never orphan
        if let Some(mut vp) = self.clip_video_player.take() {
            vp.stop();
        }
        drop(self.studio_recorder.take());
        // 5. Signal background hotkey, soundboard, studio preview, clip recorder & WASAPI threads to stop
        self.soundboard.signal_stop();
        self.studio_preview.signal_stop();
        self.clip_recorder.signal_stop();
        if let Some(hk) = &self.hotkeys {
            hk.signal_stop();
        }
        if let Some(eng) = self.engine.try_lock() {
            eng.signal_stop();
        }
        // 6. Wait for replay ffmpeg child to terminate cleanly if active (up to 800ms; 35ms when replay is off)
        let t0 = Instant::now();
        while self.clip_recorder.runtime_state().running
            && t0.elapsed() < Duration::from_millis(800)
        {
            std::thread::sleep(Duration::from_millis(25));
        }
        if t0.elapsed() < Duration::from_millis(35) {
            std::thread::sleep(Duration::from_millis(35));
        }
        std::process::exit(0);
    }
}

impl eframe::App for JimpeeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.main_hwnd.load(Ordering::Relaxed) == 0 {
            let h = find_process_main_hwnd("JIMPEE");
            if h != 0 {
                self.main_hwnd.store(h, Ordering::Release);
            }
        }
        self.process_tray_events(ctx);
        self.flush_debounced_save();
        self.poll_bg_result();

        // Optional non-interactive screenshot capture mode (`--capture-previews <dir>`)
        if let Some(seq) = &mut self.capture_seq {
            // (category, audio_tab, sb_tab, open_settings, open_clip_editor, filename)
            let shots: [(AppCategory, ActiveTab, SoundboardTab, bool, bool, &str); 7] = [
                (
                    AppCategory::Audio,
                    ActiveTab::Mixer,
                    SoundboardTab::Pads,
                    false,
                    false,
                    "jimpee_audio_mixer.png",
                ),
                (
                    AppCategory::Audio,
                    ActiveTab::Mic,
                    SoundboardTab::Pads,
                    false,
                    false,
                    "jimpee_audio_mic.png",
                ),
                (
                    AppCategory::Soundboard,
                    ActiveTab::Mixer,
                    SoundboardTab::Pads,
                    false,
                    false,
                    "jimpee_soundboard.png",
                ),
                (
                    AppCategory::Soundboard,
                    ActiveTab::Mixer,
                    SoundboardTab::Studio,
                    false,
                    false,
                    "jimpee_studio.png",
                ),
                (
                    AppCategory::Clips,
                    ActiveTab::Mixer,
                    SoundboardTab::Pads,
                    false,
                    false,
                    "jimpee_clips.png",
                ),
                (
                    AppCategory::Clips,
                    ActiveTab::Mixer,
                    SoundboardTab::Pads,
                    false,
                    true,
                    "jimpee_clip_editor.png",
                ),
                (
                    AppCategory::Audio,
                    ActiveTab::Mixer,
                    SoundboardTab::Pads,
                    true,
                    false,
                    "jimpee_settings.png",
                ),
            ];

            // Handle any completed screenshot event from the OpenGL framebuffer
            let got_img = ctx.input(|i| {
                i.events.iter().find_map(|ev| match ev {
                    egui::Event::Screenshot { image, .. } => Some(image.clone()),
                    _ => None,
                })
            });
            if let Some(img) = got_img {
                if let Some((_, _, _, _, _, fname)) = shots.get(seq.step) {
                    let _ = save_color_image_png(&seq.out_dir.join(fname), &img);
                }
                seq.step += 1;
                seq.frames_in_step = 0;
                seq.requested = false;
                if seq.step >= shots.len() {
                    std::process::exit(0);
                }
            }

            if let Some((cat, tab, sb_tab, open_settings, open_editor, _)) = shots.get(seq.step) {
                self.active_category = *cat;
                self.active_tab = *tab;
                self.soundboard_tab = *sb_tab;
                self.show_settings = *open_settings;
                if *open_editor && self.clips_ui.editor.is_none() {
                    if let Some(first) = self.clips_ui.clips.first().cloned() {
                        if let Ok(m) = load_clip_for_editor(&first.path) {
                            let mut ed = ClipEditorState::from_media(ctx, m);
                            let d = ed.media.duration_sec;
                            ed.start_sec = (d * 0.15).min(d);
                            ed.end_sec = (d * 0.85).max(ed.start_sec + 0.5).min(d);
                            ed.playhead_sec = (d * 0.45).clamp(ed.start_sec, ed.end_sec);
                            self.clips_ui.editor = Some(ed);
                        }
                    }
                } else if !*open_editor {
                    self.clips_ui.editor = None;
                }
                seq.frames_in_step += 1;
                if seq.frames_in_step >= 6 && !seq.requested {
                    seq.requested = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
                }
            }
            ctx.request_repaint();
        }

        let (close_requested, is_minimized, is_focused) = ctx.input(|i| {
            let vp = i.viewport();
            (
                vp.close_requested(),
                vp.minimized.unwrap_or(false),
                vp.focused.unwrap_or(true),
            )
        });
        self.window_minimized.store(is_minimized, Ordering::Release);

        // Always honor UpdateBgMsg::ApplyReadyToQuit even while minimized/hidden so an active update swap never stalls.
        let ready_to_quit_for_update = {
            let mut q = self.update_bg_queue.lock();
            if let Some(pos) = q
                .iter()
                .position(|m| matches!(m, UpdateBgMsg::ApplyReadyToQuit))
            {
                q.remove(pos);
                true
            } else {
                false
            }
        };
        if ready_to_quit_for_update {
            self.quit_immediately();
        }

        if close_requested {
            let keep_in_tray = self.config.lock().minimize_to_tray;
            if keep_in_tray && !self.quitting.load(Ordering::Relaxed) {
                if self.main_hwnd.load(Ordering::Relaxed) == 0 {
                    let h = find_process_main_hwnd("JIMPEE");
                    if h != 0 {
                        self.main_hwnd.store(h, Ordering::Release);
                    }
                }
                self.stop_clip_video_player_async();
                self.studio_preview.stop();
                if let Some(ed) = &mut self.clips_ui.editor {
                    ed.is_playing = false;
                }
                self.clips_ui.drop_popup = None;
                self.window_hidden.store(true, Ordering::Release);
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else {
                self.quit_immediately();
            }
        }

        // Never spin OpenGL SwapBuffers when hidden in tray or minimized in taskbar (true 0% idle GPU)
        if self.window_hidden.load(Ordering::Acquire) || is_minimized {
            if self.last_save_request.take().is_some() {
                let cfg = self.config.lock().clone();
                spawn_save_config_serialized(cfg);
            }
            return;
        }

        if let Some(diag) = self.diag_bg_result.lock().take() {
            self.bug_report_ui.set_diagnostics(diag);
            if !self.bug_report_ui.submitting {
                self.bug_report_ui.feedback = "Diagnostics ready.".into();
            }
        }

        if let Some(submit_res) = self.bug_submit_bg_result.lock().take() {
            self.bug_report_ui.submitting = false;
            match submit_res {
                BugReportSubmitResult::Submitted {
                    issue_number,
                    issue_url,
                } => {
                    self.bug_report_ui.feedback.clear();
                    self.bug_report_ui.error_feedback.clear();
                    self.bug_report_ui.last_submitted_issue = Some((issue_number, issue_url));
                    self.bug_report_ui.title.clear();
                    self.bug_report_ui.description.clear();
                    self.bug_report_ui.steps.clear();
                }
                BugReportSubmitResult::NotConfigured => {
                    self.bug_report_ui.feedback.clear();
                    self.bug_report_ui.error_feedback =
                        "Direct bug report relay is not configured in this build yet. Use 'Copy Report' or 'Open on GitHub' below.".into();
                }
                BugReportSubmitResult::RateLimited(msg) => {
                    self.bug_report_ui.feedback.clear();
                    self.bug_report_ui.error_feedback = msg;
                }
                BugReportSubmitResult::Error(msg) => {
                    self.bug_report_ui.feedback.clear();
                    self.bug_report_ui.error_feedback = msg;
                }
            }
        }

        if let Some(eng) = self.engine.try_lock() {
            self.meters = eng.meter_snapshot();
        }
        self.apo_status.active_live = self.meters.mic_apo_active;
        self.sb_runtime = self.soundboard.runtime_state();
        self.studio_preview_state = self.studio_preview.state();
        self.clips_runtime = self.clip_recorder.runtime_state();

        if let Some(target) = self.clips_ui.redetect_wait_gen {
            let rt = &self.clips_runtime;
            let still_detecting =
                rt.encoder_label.is_empty() || rt.encoder_label == "Detecting GPU...";
            if rt.probe_gen >= target && !still_detecting {
                self.clips_ui.redetect_wait_gen = None;
                self.clips_ui.error_msg.clear();
                self.clips_ui.status_msg = if rt.is_hardware_gpu {
                    format!(
                        "Detected: {} · {} ({})",
                        rt.encoder_label, rt.codec_label, rt.pipeline_label
                    )
                } else {
                    format!(
                        "Detected: {} (no compatible GPU encoder found)",
                        rt.encoder_label
                    )
                };
            }
        }

        // Poll live 30 FPS video preview frames if playing inside Clip Video Editor
        // Automatically skips CUT segments via `nle.next_kept_time()` so playback previews the exact montage!
        if let Some(vp) = &mut self.clip_video_player {
            let (playing, playhead, maybe_frame) = vp.poll_frame(&mut self.clip_video_frame_seq);
            let mut jump_to: Option<f32> = None;
            let mut stop_now = false;

            if maybe_frame.is_some() {
                self.clip_video_had_frame = true;
            }

            if let Some(ed) = &mut self.clips_ui.editor {
                ed.playhead_sec = playhead;
                if let Some(frame) = maybe_frame {
                    ed.update_preview_frame(ctx, &frame);
                }
                if playing {
                    match ed.nle.next_kept_time(playhead) {
                        Some(next_t) if (next_t - playhead).abs() > 0.03 => {
                            jump_to = Some(next_t);
                        }
                        Some(_) => {
                            ed.is_playing = true;
                        }
                        None => {
                            ed.is_playing = false;
                            stop_now = true;
                        }
                    }
                } else if !self.clip_video_had_frame {
                    // Stream exited before producing any frame (decode error / early EOF) — never loop
                    ed.is_playing = false;
                    stop_now = true;
                } else if let Some(next_t) = ed.nle.next_kept_time(self.clip_video_seg_end) {
                    // Advance strictly past the finished segment to the exact start of the next kept segment
                    if next_t >= self.clip_video_seg_end - 1e-4 {
                        jump_to = Some(next_t);
                    } else {
                        ed.is_playing = false;
                        stop_now = true;
                    }
                } else {
                    ed.is_playing = false;
                    stop_now = true;
                }
            } else if !playing {
                stop_now = true;
            }

            if let Some(next_t) = jump_to {
                if self.start_editor_playback_from(next_t, false) {
                    ctx.request_repaint_after(Duration::from_millis(33));
                }
            } else if stop_now {
                self.stop_clip_video_player_async();
                self.studio_preview.stop();
            } else {
                ctx.request_repaint_after(Duration::from_millis(33));
            }
        }

        // Drain async Clips messages (gallery scan, saved replay, Discord <10MB compression, tools install)
        let clips_msgs: Vec<ClipsBgMsg> = {
            let mut q = self.clips_bg_queue.lock();
            std::mem::take(&mut *q)
        };
        for msg in clips_msgs {
            match msg {
                ClipsBgMsg::GalleryLoaded(list) => {
                    self.clips_ui.clips = list;
                    self.clips_ui.prune_thumbs();
                }
                ClipsBgMsg::ClipSaved(info) => {
                    self.clips_ui.busy = false;
                    self.clips_ui.error_msg.clear();
                    let mb = info.size_bytes as f64 / (1024.0 * 1024.0);
                    self.clips_ui.status_msg = format!(
                        "Saved '{}' ({:.1}s · {:.1} MB)!",
                        info.name, info.duration_sec, mb
                    );
                    self.clips_ui.clips.retain(|c| c.path != info.path);
                    self.clips_ui.clips.insert(0, info);
                }
                ClipsBgMsg::EditorLoaded {
                    media,
                    track_info,
                    sidecar,
                } => {
                    self.clips_ui.busy = false;
                    self.clips_ui.show_settings = false;
                    self.clips_ui.error_msg.clear();
                    self.clips_ui.status_msg.clear();
                    self.stop_clip_video_player_async();
                    self.studio_preview.stop();
                    self.clips_ui.editor = Some(ClipEditorState::from_loaded(
                        ctx, media, track_info, sidecar,
                    ));
                    self.request_nle_preview_audio(ctx);
                }
                ClipsBgMsg::PreviewFrame { gen_id, frame } => {
                    if gen_id == self.clip_seek_gen.load(Ordering::Relaxed) {
                        if let Some(ed) = &mut self.clips_ui.editor {
                            if !ed.is_playing {
                                ed.update_preview_frame(ctx, &frame);
                            }
                        }
                    }
                }
                ClipsBgMsg::PreviewAudioRendered { gen_id, samples } => {
                    if gen_id == self.clip_audio_mix_gen.load(Ordering::Relaxed) {
                        let restart_audio_from = if let Some(ed) = &mut self.clips_ui.editor {
                            ed.update_preview_audio(samples);
                            if ed.is_playing {
                                Some(ed.playhead_sec)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(cur_t) = restart_audio_from {
                            if let Some(ed) = &self.clips_ui.editor {
                                let seg_end = ed
                                    .nle
                                    .segments
                                    .iter()
                                    .find(|s| {
                                        s.enabled
                                            && cur_t >= s.start_sec - 0.01
                                            && cur_t < s.end_sec
                                    })
                                    .map(|s| s.end_sec)
                                    .unwrap_or(ed.media.duration_sec.max(cur_t + 0.1));
                                if !ed.preview_audio_48k.is_empty() {
                                    let mon_dev = self
                                        .config
                                        .lock()
                                        .channels
                                        .get(&ChannelId::Master)
                                        .and_then(|c| c.device_id.clone());
                                    let pseudo_media = LoadedStudioMedia {
                                        title: ed.media.name.clone(),
                                        source_path: ed.media.path.clone(),
                                        has_video: true,
                                        duration_sec: ed.media.duration_sec,
                                        samples_48k: ed.preview_audio_48k.clone(),
                                        waveform_peaks: Vec::new(),
                                    };
                                    let p = StudioEditParams {
                                        start_sec: cur_t,
                                        end_sec: seg_end,
                                        normalize: false,
                                        fade_in_ms: 0.0,
                                        fade_out_ms: 0.0,
                                        ..Default::default()
                                    };
                                    self.studio_preview
                                        .play_selection(&pseudo_media, &p, mon_dev);
                                }
                            }
                        }
                    }
                }
                ClipsBgMsg::PreviewAudioFailed { gen_id } => {
                    if gen_id == self.clip_audio_mix_gen.load(Ordering::Relaxed) {
                        if let Some(ed) = &mut self.clips_ui.editor {
                            ed.audio_mix_rendering = false;
                        }
                    }
                }
                ClipsBgMsg::NleExportReady { clip, tier } => {
                    self.clips_ui.busy = false;
                    self.clips_ui.error_msg.clear();
                    let mb = clip.size_bytes as f64 / (1024.0 * 1024.0);
                    self.clips_ui.clips.retain(|c| c.path != clip.path);
                    self.clips_ui.clips.insert(0, clip.clone());
                    if let Some(tier) = tier {
                        self.clips_ui.status_msg = format!(
                            "Ready for Discord ({}) — {:.2} MB! Drag & drop from the popup window.",
                            tier.label(),
                            mb
                        );
                        self.clips_ui.drop_popup = Some(DiscordDropPopupState {
                            clip,
                            tier,
                            feedback: String::new(),
                        });
                    } else {
                        self.clips_ui.status_msg = format!(
                            "Exported edited MP4 '{}' ({:.1}s · {:.2} MB)!",
                            clip.name, clip.duration_sec, mb
                        );
                    }
                }
                ClipsBgMsg::ToolsReady {
                    status,
                    recorder,
                    message,
                } => {
                    self.clip_recorder.signal_stop();
                    self.clip_recorder = recorder;
                    self.clips_ui.redetect_wait_gen = None;
                    self.studio_tools = status;
                    self.clips_ui.busy = false;
                    self.studio_ui.busy = false;
                    self.studio_ui.progress = 1.0;
                    self.clips_ui.error_msg.clear();
                    self.studio_ui.error_msg.clear();
                    self.clips_ui.status_msg = message.clone();
                    self.studio_ui.status_msg = message;
                    self.reload_hotkeys(ctx);
                }
                ClipsBgMsg::DropPopupFeedback(msg) => {
                    if let Some(pop) = &mut self.clips_ui.drop_popup {
                        pop.feedback = msg;
                    }
                }
                ClipsBgMsg::Status(s) => {
                    self.clips_ui.status_msg = s;
                    self.clips_ui.error_msg.clear();
                }
                ClipsBgMsg::Error(e) => {
                    self.clips_ui.busy = false;
                    self.clips_ui.error_msg = e;
                }
            }
        }

        // Drain async Auto-Updater & startup registry messages
        let update_msgs: Vec<UpdateBgMsg> = {
            let mut q = self.update_bg_queue.lock();
            std::mem::take(&mut *q)
        };
        for msg in update_msgs {
            match msg {
                UpdateBgMsg::CheckDone(res) => {
                    self.updater_ui.checking = false;
                    match res {
                        UpdateCheckResult::UpToDate(v) => {
                            self.updater_ui.status = UpdateUiStatus::UpToDate;
                            self.updater_ui.available = None;
                            self.updater_ui.error_text.clear();
                            self.updater_ui.status_text = format!("You're up to date (v{v}).");
                        }
                        UpdateCheckResult::Available(info) => {
                            self.updater_ui.status = if info.is_newer {
                                UpdateUiStatus::Available
                            } else {
                                UpdateUiStatus::UpToDate
                            };
                            self.updater_ui.error_text.clear();
                            self.updater_ui.status_text = format!(
                                "Version v{} is available (current: v{}).",
                                info.latest_version, info.current_version
                            );
                            self.updater_ui.available = Some(info);
                        }
                        UpdateCheckResult::NoReleasesYet => {
                            self.updater_ui.status = UpdateUiStatus::NoReleasesYet;
                            self.updater_ui.available = None;
                            self.updater_ui.error_text.clear();
                            self.updater_ui.status_text =
                                format!("v{CURRENT_VERSION} — No release published on GitHub yet.");
                        }
                        UpdateCheckResult::Error(e) => {
                            self.updater_ui.status = UpdateUiStatus::Error;
                            self.updater_ui.error_text = e;
                        }
                    }
                }
                UpdateBgMsg::ApplyProgress(p, txt) => {
                    self.updater_ui.status = UpdateUiStatus::Applying;
                    self.updater_ui.applying = true;
                    self.updater_ui.progress = p;
                    self.updater_ui.status_text = txt;
                    self.updater_ui.error_text.clear();
                }
                UpdateBgMsg::ApplyReadyToQuit => {
                    self.quit_immediately();
                }
                UpdateBgMsg::ApplyError(e) => {
                    self.updater_ui.status = UpdateUiStatus::Error;
                    self.updater_ui.applying = false;
                    self.updater_ui.error_text = e;
                }
                UpdateBgMsg::StartWithWindowsStatus(enabled) => {
                    self.updater_ui.start_with_windows = enabled;
                    if !self.setup_ui.start_with_windows_touched {
                        self.setup_ui.start_with_windows = enabled;
                    }
                }
                UpdateBgMsg::StartWithWindowsError(err, actual) => {
                    self.updater_ui.error_text = err;
                    self.updater_ui.start_with_windows = actual;
                }
            }
        }

        // Drain async Studio download/export messages
        let studio_msgs: Vec<StudioBgMsg> = {
            let mut q = self.studio_bg_queue.lock();
            std::mem::take(&mut *q)
        };
        for msg in studio_msgs {
            match msg {
                StudioBgMsg::Loading(txt) => {
                    self.studio_ui.busy = true;
                    self.studio_ui.progress = 0.35;
                    self.studio_ui.error_msg.clear();
                    self.studio_ui.status_msg = txt;
                }
                StudioBgMsg::Progress(p, txt) => {
                    self.studio_ui.progress = p;
                    self.studio_ui.status_msg = txt;
                }
                StudioBgMsg::ToolsChecked(st) => {
                    self.studio_tools = st;
                }
                StudioBgMsg::CookiesLoaded => {
                    self.studio_ui.cookies_file_loaded = true;
                    self.studio_ui.cookies_browser = "file".into();
                    self.studio_ui.error_msg.clear();
                    self.studio_ui.status_msg =
                        "YouTube cookies.txt saved! Ready to download.".into();
                }
                StudioBgMsg::MediaLoaded(media) => {
                    self.studio_ui.busy = false;
                    self.studio_ui.progress = 1.0;
                    self.studio_ui.status_msg = format!(
                        "Loaded '{}' ({:.1}s) — drag IN / OUT handles to trim!",
                        media.title, media.duration_sec
                    );
                    self.studio_ui.set_loaded_media(media);
                }
                StudioBgMsg::ExportedToSoundboard {
                    clip_name,
                    wav_path,
                } => {
                    self.studio_ui.busy = false;
                    self.studio_ui.progress = 1.0;
                    self.studio_ui.error_msg.clear();
                    self.studio_ui.last_exported_to_sb = true;
                    self.studio_ui.status_msg =
                        format!("Added '{}' directly to your Soundboard!", clip_name);
                    {
                        let mut cfg = self.config.lock();
                        let color_index = (cfg.soundboard.clips.len() % 6) as u8;
                        let id = next_sound_clip_id();
                        cfg.soundboard.clips.push(SoundClip {
                            id,
                            name: if clip_name.trim().is_empty() {
                                "Studio Clip".into()
                            } else {
                                clip_name
                            },
                            path: wav_path,
                            volume: 1.0,
                            hotkey: String::new(),
                            color_index,
                        });
                    }
                    self.last_save_request = Some(Instant::now());
                }
                StudioBgMsg::ExportedFile(path) => {
                    self.studio_ui.busy = false;
                    self.studio_ui.progress = 1.0;
                    self.studio_ui.error_msg.clear();
                    self.studio_ui.last_exported_to_sb = false;
                    self.studio_ui.status_msg = format!("Exported cleanly to: {path}");
                }
                StudioBgMsg::Error(err) => {
                    self.studio_ui.busy = false;
                    self.studio_ui.error_msg = err;
                }
            }
        }
        // Only clone WASAPI sessions when the background poller actually produced a newer snapshot
        let cur_sess_gen = self.shared_sessions_gen.load(Ordering::Acquire);
        if cur_sess_gen != self.sessions_gen {
            if let Some(sess) = self.shared_sessions.try_lock() {
                self.sessions = sess.clone();
                self.sessions_gen = cur_sess_gen;
            }
        }
        // Drain any files selected via the async Explorer picker or dropped onto the window
        let mut pending_files: Vec<String> = {
            let mut q = self.picked_sound_paths.lock();
            std::mem::take(&mut *q)
        };
        let dropped: Vec<String> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.as_ref().map(|p| p.to_string_lossy().to_string()))
                .collect()
        });
        if !dropped.is_empty() && !self.show_setup {
            if self.active_category == AppCategory::Soundboard
                && self.soundboard_tab == SoundboardTab::Studio
            {
                if let Some(first) = dropped.into_iter().next() {
                    self.studio_preview.stop();
                    self.studio_ui.busy = true;
                    self.studio_ui.progress = 0.4;
                    self.studio_ui.error_msg.clear();
                    self.studio_ui.status_msg = "Decoding dropped media...".into();
                    let q = self.studio_bg_queue.clone();
                    let ctx_c = ctx.clone();
                    let _ = std::thread::Builder::new()
                        .name("jimpee-studio-drop".into())
                        .spawn(move || {
                            match load_local_media(&first) {
                                Ok(m) => q.lock().push(StudioBgMsg::MediaLoaded(m)),
                                Err(e) => q.lock().push(StudioBgMsg::Error(e)),
                            }
                            ctx_c.request_repaint();
                        });
                }
            } else {
                self.leave_media_playback_on_nav(AppCategory::Soundboard);
                self.active_category = AppCategory::Soundboard;
                self.soundboard_tab = SoundboardTab::Pads;
                pending_files.extend(dropped);
            }
        }
        if !pending_files.is_empty() {
            self.import_sound_paths(pending_files);
        }

        self.hotkey_dirty.swap(false, Ordering::Relaxed);

        // First-launch / Re-run Full-Page Setup Wizard
        if self.show_setup {
            let mut setup_repaint: Option<Duration> = None;
            let mut sched_setup = |d: Duration| {
                setup_repaint = Some(match setup_repaint {
                    Some(cur) => cur.min(d),
                    None => d,
                });
            };
            match self.setup_ui.step {
                SetupStep::Audio => {
                    sched_setup(Duration::from_millis(if is_focused { 40 } else { 125 }));
                }
                SetupStep::Clips => {
                    if self.clips_ui.busy
                        || self.clips_runtime.encoder_label.is_empty()
                        || self.clips_runtime.encoder_label == "Detecting GPU..."
                    {
                        sched_setup(Duration::from_millis(160));
                    }
                }
                SetupStep::Preferences => {}
            }
            if self.bg_busy.load(Ordering::Acquire) {
                sched_setup(Duration::from_millis(160));
            }
            if let Some(d) = setup_repaint {
                ctx.request_repaint_after(d);
            }

            let view_ctx = SetupViewContext {
                devices: &self.devices,
                meters: &self.meters,
                driver_status: &self.driver_status,
                apo_status: &self.apo_status,
                studio_tools: &self.studio_tools,
                clips_runtime: &self.clips_runtime,
                clips_busy: self.clips_ui.busy,
                clips_status: &self.clips_ui.status_msg,
                clips_error: &self.clips_ui.error_msg,
                driver_feedback: &self.driver_feedback,
                bg_busy: self.bg_busy.load(Ordering::Acquire),
            };
            let setup_events = render_setup_view(ctx, &mut self.setup_ui, &view_ctx);
            for ev in setup_events {
                match ev {
                    SetupEvent::RefreshDevices => self.run_refresh_devices(ctx),
                    SetupEvent::PreviewMicDevice(dev_id) => {
                        {
                            let mut cfg = self.config.lock();
                            if let Some(mic) = cfg.channels.get_mut(&ChannelId::Mic) {
                                mic.device_id = dev_id;
                            }
                        }
                        // Restart engine for live mic meter preview without persisting draft yet
                        let cfg = self.config.lock().clone();
                        let eng_arc = self.engine.clone();
                        let ctx_clone = ctx.clone();
                        let _ = std::thread::Builder::new()
                            .name("jimpee-setup-mic-preview".into())
                            .spawn(move || {
                                let mut eng = eng_arc.lock();
                                eng.update_config(cfg);
                                eng.start();
                                ctx_clone.request_repaint();
                            });
                    }
                    SetupEvent::InstallFfmpeg => self.run_install_clips_tools(ctx),
                    SetupEvent::InstallMicApo(mic_id) => {
                        {
                            let mut cfg = self.config.lock();
                            if let Some(mic) = cfg.channels.get_mut(&ChannelId::Mic) {
                                mic.device_id = mic_id.clone();
                            }
                        }
                        self.setup_ui.original_mic_id = mic_id;
                        self.run_install_mic_apo(ctx);
                    }
                    SetupEvent::InstallDrivers => self.run_install_virtual_drivers(ctx),
                    SetupEvent::Complete => self.apply_setup_wizard(ctx),
                    SetupEvent::Skip => self.skip_setup_wizard(ctx),
                }
            }
            return;
        }

        // Adaptive Zero-Idle-GPU repaint cadence: only tick continuously when live visual telemetry,
        // playback, recording, or a pending debounced save requires it — static tabs sleep at 0 FPS.
        let mut next_repaint: Option<Duration> = None;
        let mut schedule = |d: Duration| {
            next_repaint = Some(match next_repaint {
                Some(cur) => cur.min(d),
                None => d,
            });
        };
        match self.active_category {
            AppCategory::Audio => match self.active_tab {
                ActiveTab::Mixer => {
                    let any_audio = self.meters.peaks.values().any(|&p| p > 0.002);
                    if any_audio {
                        schedule(Duration::from_millis(if is_focused { 40 } else { 125 }));
                    } else {
                        schedule(Duration::from_millis(if is_focused { 250 } else { 500 }));
                    }
                }
                ActiveTab::Mic => {
                    let mic_active = self.meters.mic_telemetry.gate_open
                        || self.meters.mic_telemetry.vad_probability > 0.05
                        || self
                            .meters
                            .peaks
                            .get(&ChannelId::Mic)
                            .copied()
                            .unwrap_or(0.0)
                            > 0.002;
                    if mic_active {
                        schedule(Duration::from_millis(if is_focused { 40 } else { 125 }));
                    } else {
                        schedule(Duration::from_millis(if is_focused { 250 } else { 500 }));
                    }
                }
                ActiveTab::Chat => {
                    let chat_active = self.meters.chat_vad_probability > 0.05
                        || self
                            .meters
                            .peaks
                            .get(&ChannelId::Chat)
                            .copied()
                            .unwrap_or(0.0)
                            > 0.002;
                    if chat_active {
                        schedule(Duration::from_millis(if is_focused { 40 } else { 125 }));
                    } else {
                        schedule(Duration::from_millis(if is_focused { 250 } else { 500 }));
                    }
                }
                ActiveTab::Game | ActiveTab::Media | ActiveTab::Aux => {}
            },
            AppCategory::Soundboard => match self.soundboard_tab {
                SoundboardTab::Pads => {
                    if !self.sb_runtime.playing_progress.is_empty() {
                        schedule(Duration::from_millis(40));
                    }
                }
                SoundboardTab::Studio => {
                    if self.studio_preview_state.is_playing || self.studio_recorder.is_some() {
                        schedule(Duration::from_millis(40));
                    }
                }
            },
            AppCategory::Clips => {
                if self.clip_video_player.is_some() {
                    schedule(Duration::from_millis(33));
                } else if self
                    .clips_ui
                    .editor
                    .as_ref()
                    .map(|e| e.audio_mix_dirty)
                    .unwrap_or(false)
                {
                    schedule(Duration::from_millis(40));
                } else if self.clips_ui.redetect_wait_gen.is_some()
                    || self.clips_runtime.encoder_label.is_empty()
                    || self.clips_runtime.encoder_label == "Detecting GPU..."
                {
                    schedule(Duration::from_millis(200));
                } else if self.clips_runtime.running && self.clips_ui.editor.is_none() {
                    let target_buf = self.config.lock().clips.buffer_seconds as f32;
                    let interval_ms = if self.clips_runtime.buffered_seconds >= target_buf {
                        2000
                    } else {
                        500
                    };
                    schedule(Duration::from_millis(interval_ms));
                } else if self.clips_ui.editor.is_none() && self.config.lock().clips.enabled {
                    // Waiting for a game, or counting down after one closed
                    schedule(Duration::from_secs(1));
                }
            }
        }
        if let Some(ts) = self.last_save_request {
            let rem = Duration::from_millis(260).saturating_sub(ts.elapsed());
            schedule(rem.max(Duration::from_millis(25)));
        }
        if let Some(d) = next_repaint {
            ctx.request_repaint_after(d);
        }

        // 1. Sleek Apple-Style Vertical Left Category Sidebar (extensible for future JIMPEE modules)
        egui::SidePanel::left("jimpee_sidebar")
            .exact_width(82.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(BG_HEADER)
                    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                    .inner_margin(egui::Margin::symmetric(6, 12)),
            )
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    // Brand Emblem + Wordmark at top of rail
                    let (emblem_r, _) = ui.allocate_exact_size(vec2(26.0, 22.0), Sense::hover());
                    let p = ui.painter();
                    let cx = emblem_r.center().x;
                    let cy = emblem_r.center().y;
                    p.rect_filled(
                        Rect::from_center_size(pos2(cx - 6.0, cy), vec2(3.0, 10.0)),
                        CornerRadius::same(1),
                        TEXT_SECONDARY,
                    );
                    p.rect_filled(
                        Rect::from_center_size(pos2(cx, cy), vec2(3.0, 17.0)),
                        CornerRadius::same(1),
                        ACCENT_BLUE,
                    );
                    p.rect_filled(
                        Rect::from_center_size(pos2(cx + 6.0, cy), vec2(3.0, 12.5)),
                        CornerRadius::same(1),
                        TEXT_SECONDARY,
                    );
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("JIMPEE")
                            .size(10.5)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );

                    ui.add_space(14.0);
                    ui.separator();
                    ui.add_space(10.0);

                    // Category 1: Audio (Sonar-style Mixer + DSP + Mic AI NC)
                    if draw_sidebar_item(
                        ui,
                        "Audio",
                        self.active_category == AppCategory::Audio,
                        SidebarIcon::Audio,
                    ) {
                        self.leave_media_playback_on_nav(AppCategory::Audio);
                        self.active_category = AppCategory::Audio;
                    }

                    ui.add_space(6.0);

                    // Category 2: Soundboard (Pads + Built-in YouTube Clip Studio)
                    if draw_sidebar_item(
                        ui,
                        "Soundboard",
                        self.active_category == AppCategory::Soundboard,
                        SidebarIcon::Soundboard,
                    ) {
                        self.leave_media_playback_on_nav(AppCategory::Soundboard);
                        self.request_studio_tools_check(ctx);
                        self.active_category = AppCategory::Soundboard;
                    }

                    ui.add_space(6.0);

                    // Category 3: Clips (GPU Instant Replay + Discord <10MB Compressor)
                    if draw_sidebar_item(
                        ui,
                        "Clips",
                        self.active_category == AppCategory::Clips,
                        SidebarIcon::Clips(self.clips_runtime.running),
                    ) {
                        self.leave_media_playback_on_nav(AppCategory::Clips);
                        self.request_studio_tools_check(ctx);
                        self.active_category = AppCategory::Clips;
                        self.refresh_clips_gallery(ctx);
                    }
                });

                // Bottom-anchored Settings & Bug Report buttons (mutually exclusive modals)
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                    ui.add_space(4.0);
                    if widgets::gear_circle_button(ui, "Settings & Shortcuts").clicked() {
                        self.show_settings = !self.show_settings;
                        if self.show_settings {
                            self.show_bug_report = false;
                        }
                    }
                    ui.add_space(6.0);
                    if widgets::bug_circle_button(ui, "Report a Bug (no login required)").clicked()
                    {
                        self.show_bug_report = !self.show_bug_report;
                        if self.show_bug_report {
                            self.show_settings = false;
                            if !self.bug_report_ui.submitting {
                                self.bug_report_ui.clear_submit_status();
                            }
                            self.request_diagnostics_refresh(ctx);
                        }
                    }
                });
            });

        // 2. Context-Aware Top Toolbar (changes cleanly per left category)
        egui::TopBottomPanel::top("jimpee_topbar")
            .exact_height(54.0)
            .frame(
                egui::Frame::new()
                    .fill(BG_TOPBAR)
                    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                    .inner_margin(egui::Margin::symmetric(16, 10)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| match self.active_category {
                    AppCategory::Audio => {
                        // Apple Segmented Control for Audio Sub-Tabs
                        egui::Frame::new()
                            .fill(BG_WELL)
                            .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                            .corner_radius(CornerRadius::same(9))
                            .inner_margin(egui::Margin::same(3))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                let tabs = [
                                    (ActiveTab::Mixer, "Mixer"),
                                    (ActiveTab::Game, "Game"),
                                    (ActiveTab::Chat, "Chat"),
                                    (ActiveTab::Media, "Media"),
                                    (ActiveTab::Aux, "Aux"),
                                    (ActiveTab::Mic, "Mic"),
                                ];
                                for (tab, label) in tabs {
                                    let active = self.active_tab == tab;
                                    let btn = egui::Button::new(
                                        RichText::new(label).size(12.2).color(if active {
                                            Color32::WHITE
                                        } else {
                                            TEXT_SECONDARY
                                        }),
                                    )
                                    .fill(if active {
                                        Color32::from_rgb(48, 51, 61)
                                    } else {
                                        Color32::TRANSPARENT
                                    })
                                    .stroke(if active {
                                        Stroke::new(
                                            1.0_f32,
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 18),
                                        )
                                    } else {
                                        Stroke::NONE
                                    })
                                    .corner_radius(CornerRadius::same(6))
                                    .min_size(vec2(56.0, 24.0));

                                    if ui.add(btn).clicked() {
                                        self.active_tab = tab;
                                    }
                                }
                            });

                        // Right-aligned calm status & controls
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if let Some(info) = &self.updater_ui.available {
                                if info.is_newer {
                                    let upd_btn = egui::Button::new(
                                        RichText::new(format!("Update v{}", info.latest_version))
                                            .size(11.0)
                                            .color(Color32::WHITE),
                                    )
                                    .fill(ACCENT_BLUE)
                                    .corner_radius(CornerRadius::same(12));
                                    if ui
                                        .add(upd_btn)
                                        .on_hover_text("Click to review & install the latest JIMPEE update from GitHub")
                                        .clicked()
                                    {
                                        self.show_settings = true;
                                        self.show_bug_report = false;
                                    }
                                }
                            }
                            // Quiet Driver Status Indicator (crisp vector dot)
                            let drv_ok = self.driver_status.virtual_drivers_detected
                                || self.apo_status.active_live;
                            let drv_col = if drv_ok { ACCENT_GREEN } else { ACCENT_AMBER };
                            let drv_btn = egui::Button::new(
                                RichText::new(if drv_ok {
                                    "Audio Ready"
                                } else {
                                    "Setup Drivers"
                                })
                                .size(11.0)
                                .color(if drv_ok { TEXT_SECONDARY } else { drv_col }),
                            )
                            .fill(BG_CARD)
                            .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                            .corner_radius(CornerRadius::same(12));

                            if ui
                                .add(drv_btn)
                                .on_hover_text(&self.driver_status.message)
                                .clicked()
                            {
                                self.show_settings = true;
                                self.show_bug_report = false;
                            }
                            widgets::status_dot(ui, drv_col, true);

                            // Sober Streamer Mode pill
                            let streamer_on = self.config.lock().streamer_mode.enabled;
                            let sm_btn = egui::Button::new(
                                RichText::new("Streamer").size(11.2).color(if streamer_on {
                                    Color32::WHITE
                                } else {
                                    TEXT_SECONDARY
                                }),
                            )
                            .fill(if streamer_on {
                                Color32::from_rgba_unmultiplied(10, 132, 255, 50)
                            } else {
                                BG_CARD
                            })
                            .stroke(Stroke::new(
                                1.0_f32,
                                if streamer_on {
                                    ACCENT_BLUE
                                } else {
                                    BORDER_HAIRLINE
                                },
                            ))
                            .corner_radius(CornerRadius::same(12));

                            if ui
                                .add(sm_btn)
                                .on_hover_text("Toggle Dual Personal + Stream Mix")
                                .clicked()
                            {
                                self.toggle_streamer_mode(ctx);
                            }
                        });
                    }
                    AppCategory::Soundboard => {
                        // Apple Segmented Control inside Soundboard: Pads | Studio
                        egui::Frame::new()
                            .fill(BG_WELL)
                            .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                            .corner_radius(CornerRadius::same(9))
                            .inner_margin(egui::Margin::same(3))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                let tabs = [
                                    (SoundboardTab::Pads, "Soundboard"),
                                    (SoundboardTab::Studio, "Studio"),
                                ];
                                for (tab, label) in tabs {
                                    let active = self.soundboard_tab == tab;
                                    let btn = egui::Button::new(
                                        RichText::new(label).size(12.2).color(if active {
                                            Color32::WHITE
                                        } else {
                                            TEXT_SECONDARY
                                        }),
                                    )
                                    .fill(if active {
                                        Color32::from_rgb(48, 51, 61)
                                    } else {
                                        Color32::TRANSPARENT
                                    })
                                    .stroke(if active {
                                        Stroke::new(
                                            1.0_f32,
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 18),
                                        )
                                    } else {
                                        Stroke::NONE
                                    })
                                    .corner_radius(CornerRadius::same(6))
                                    .min_size(vec2(78.0, 24.0));

                                    if ui.add(btn).clicked() {
                                        if tab == SoundboardTab::Studio {
                                            self.request_studio_tools_check(ctx);
                                        } else {
                                            self.studio_preview.stop();
                                        }
                                        self.soundboard_tab = tab;
                                    }
                                }
                            });

                        ui.add_space(10.0);
                        let subtitle = match self.soundboard_tab {
                            SoundboardTab::Pads => {
                                "Post-AI Noise Cancellation  ·  Direct Mic Injection"
                            }
                            SoundboardTab::Studio => {
                                "YouTube Downloader  ·  Waveform Trimmer & Soundboard Maker"
                            }
                        };
                        ui.label(RichText::new(subtitle).size(11.5).color(TEXT_MUTED));
                    }
                    AppCategory::Clips => {
                        ui.label(
                            RichText::new("Clips")
                                .size(14.5)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("GPU Instant Replay  ·  Mini-NLE Editor  ·  2-Track Audio  ·  Discord Ready")
                                .size(11.5)
                                .color(TEXT_MUTED),
                        );
                    }
                });
            });

        // 3. Main Workspace (dispatched by left category)
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG_ROOT)
                    .inner_margin(egui::Margin::symmetric(16, 14)),
            )
            .show(ctx, |ui| match self.active_category {
                AppCategory::Clips => {
                    let modals_open = self.show_settings || self.show_bug_report;
                    let events = {
                        let mut cfg = self.config.lock();
                        render_clips_view(
                            ui,
                            &mut self.clips_ui,
                            &mut cfg.clips,
                            &self.clips_runtime,
                            &self.studio_tools,
                            modals_open,
                        )
                    };
                    for ev in events {
                        match ev {
                            ClipsEvent::ToggleReplay => {
                                self.sync_clip_recorder(false);
                            }
                            ClipsEvent::ConfigChanged { restart_recorder } => {
                                self.sync_clip_recorder(restart_recorder);
                                ctx.request_repaint();
                            }
                            ClipsEvent::RedetectGpu => {
                                let target = self.clips_runtime.probe_gen.saturating_add(1);
                                self.clips_ui.redetect_wait_gen = Some(target);
                                self.clip_recorder.redetect_gpu();
                                self.clips_ui.error_msg.clear();
                                self.clips_ui.status_msg =
                                    "Re-detecting GPU hardware encoder...".into();
                                ctx.request_repaint();
                            }
                            ClipsEvent::HotkeyChanged => {
                                let (save_hk, bookmark_hk) = {
                                    let c = self.config.lock();
                                    (
                                        c.clips.save_hotkey.trim().to_string(),
                                        c.clips.bookmark_hotkey.trim().to_string(),
                                    )
                                };
                                let invalid_spec = if !save_hk.is_empty()
                                    && parse_hotkey(&save_hk).is_none()
                                {
                                    Some(("Save Clip", save_hk))
                                } else if !bookmark_hk.is_empty()
                                    && parse_hotkey(&bookmark_hk).is_none()
                                {
                                    Some(("Drop Bookmark", bookmark_hk))
                                } else {
                                    None
                                };
                                if let Some((field, bad)) = invalid_spec {
                                    self.clips_ui.status_msg.clear();
                                    self.clips_ui.error_msg = format!(
                                        "Invalid {field} hotkey '{bad}' — use '+' between modifiers and key (e.g. Ctrl+G or Ctrl+Alt+F9)."
                                    );
                                } else {
                                    self.clips_ui.error_msg.clear();
                                    self.last_save_request = Some(Instant::now());
                                    self.reload_hotkeys(ctx);
                                    self.clips_ui.status_msg = "Clips hotkeys updated!".into();
                                }
                            }
                            ClipsEvent::SaveReplayNow => {
                                self.clips_ui.busy = true;
                                self.clips_ui.error_msg.clear();
                                self.clips_ui.status_msg = "Saving instant replay clip...".into();
                                let rec = self.clip_recorder.clone();
                                let cq = self.clips_bg_queue.clone();
                                let ctx_c = ctx.clone();
                                let _ = std::thread::Builder::new()
                                    .name("jimpee-save-clip".into())
                                    .spawn(move || {
                                        match rec.save_replay() {
                                            Ok(info) => cq.lock().push(ClipsBgMsg::ClipSaved(info)),
                                            Err(e) => cq.lock().push(ClipsBgMsg::Error(e)),
                                        }
                                        ctx_c.request_repaint();
                                    });
                            }
                            ClipsEvent::AddBookmark => {
                                self.clips_ui.error_msg.clear();
                                let rec = self.clip_recorder.clone();
                                let cq = self.clips_bg_queue.clone();
                                let ctx_c = ctx.clone();
                                let _ = std::thread::Builder::new()
                                    .name("jimpee-add-bookmark".into())
                                    .spawn(move || {
                                        match rec.add_bookmark(None) {
                                            Ok(bm) => {
                                                let lbl = if bm.label.is_empty() {
                                                    "Highlight".to_string()
                                                } else {
                                                    bm.label
                                                };
                                                cq.lock().push(ClipsBgMsg::Status(format!(
                                                    "★ Bookmark '{lbl}' dropped at {:.1}s!",
                                                    bm.time_sec
                                                )));
                                            }
                                            Err(e) => cq.lock().push(ClipsBgMsg::Error(e)),
                                        }
                                        ctx_c.request_repaint();
                                    });
                            }
                            ClipsEvent::RefreshGallery => {
                                self.clips_ui.clear_failed_thumbs();
                                self.refresh_clips_gallery(ctx);
                            }
                            ClipsEvent::OpenClipsFolder => {
                                let dir = clips_output_dir(&self.config.lock().clips.output_dir);
                                open_clip_in_player(&dir.to_string_lossy());
                            }
                            ClipsEvent::InstallTools => {
                                self.run_install_clips_tools(ctx);
                            }
                            ClipsEvent::OpenClipEditor(path) => {
                                self.stop_clip_video_player_async();
                                self.studio_preview.stop();
                                self.clips_ui.show_settings = false;
                                self.clips_ui.busy = true;
                                self.clips_ui.error_msg.clear();
                                self.clips_ui.status_msg =
                                    "Opening clip in Mini-NLE Editor (probing tracks & filmstrip)..."
                                        .into();
                                let cq = self.clips_bg_queue.clone();
                                let ctx_c = ctx.clone();
                                let _ = std::thread::Builder::new()
                                    .name("jimpee-clip-editor-load".into())
                                    .spawn(move || {
                                        match load_clip_for_editor(&path) {
                                            Ok(media) => {
                                                let track_info = probe_clip_tracks(&path);
                                                let sidecar = load_clip_sidecar(&path);
                                                cq.lock().push(ClipsBgMsg::EditorLoaded {
                                                    media,
                                                    track_info,
                                                    sidecar,
                                                });
                                            }
                                            Err(e) => cq.lock().push(ClipsBgMsg::Error(e)),
                                        }
                                        ctx_c.request_repaint();
                                    });
                            }
                            ClipsEvent::CloseClipEditor => {
                                self.save_editor_sidecar_async();
                                self.stop_clip_video_player_async();
                                self.studio_preview.stop();
                                self.clips_ui.editor = None;
                                self.clips_ui.status_msg.clear();
                                self.clips_ui.error_msg.clear();
                            }
                            ClipsEvent::EditorPlayToggle => {
                                if self.clip_video_player.is_some() {
                                    self.stop_clip_video_player_async();
                                    self.studio_preview.stop();
                                    if let Some(ed) = &mut self.clips_ui.editor {
                                        ed.is_playing = false;
                                    }
                                } else if let Some(cur_t) =
                                    self.clips_ui.editor.as_ref().map(|e| e.playhead_sec)
                                {
                                    self.start_editor_playback_from(cur_t, true);
                                }
                            }
                            ClipsEvent::EditorSeek(t) => {
                                if self.clip_video_player.is_some() {
                                    self.stop_clip_video_player_async();
                                    self.studio_preview.stop();
                                    if let Some(ed) = &mut self.clips_ui.editor {
                                        ed.is_playing = false;
                                    }
                                }
                                if let Some(path) = self
                                    .clips_ui
                                    .editor
                                    .as_ref()
                                    .map(|ed| ed.media.path.clone())
                                {
                                    self.enqueue_clip_seek(ctx, path, t);
                                }
                            }
                            ClipsEvent::RenderPreviewAudio => {
                                self.request_nle_preview_audio(ctx);
                            }
                            ClipsEvent::ExportNle { tier } => {
                                self.save_editor_sidecar_async();
                                self.stop_clip_video_player_async();
                                self.studio_preview.stop();
                                let export_inputs =
                                    self.clips_ui.editor.as_mut().map(|ed| {
                                        ed.is_playing = false;
                                        (ed.media.path.clone(), ed.nle.clone())
                                    });
                                if let Some((path, project)) = export_inputs {
                                    let (video_codec, encoder_pref, output_dir) = {
                                        let c = self.config.lock();
                                        (
                                            c.clips.video_codec.clone(),
                                            c.clips.encoder_preference.clone(),
                                            c.clips.output_dir.clone(),
                                        )
                                    };
                                    self.clips_ui.busy = true;
                                    self.clips_ui.error_msg.clear();
                                    self.clips_ui.status_msg = match tier {
                                        Some(t) => format!(
                                            "Exporting edited clip on GPU for Discord ({})...",
                                            t.label()
                                        ),
                                        None => "Exporting edited MP4 on GPU...".into(),
                                    };
                                    let cq = self.clips_bg_queue.clone();
                                    let ctx_c = ctx.clone();
                                    let _ = std::thread::Builder::new()
                                        .name("jimpee-nle-export".into())
                                        .spawn(move || {
                                            match export_nle_clip(
                                                &path,
                                                &project,
                                                tier,
                                                &video_codec,
                                                &encoder_pref,
                                                &output_dir,
                                            ) {
                                                Ok(clip) => cq.lock().push(
                                                    ClipsBgMsg::NleExportReady { clip, tier },
                                                ),
                                                Err(e) => cq.lock().push(ClipsBgMsg::Error(e)),
                                            }
                                            ctx_c.request_repaint();
                                        });
                                }
                            }
                            ClipsEvent::PlayClipExternal(path) => open_clip_in_player(&path),
                            ClipsEvent::EditAudioInSoundboardStudio(path) => {
                                self.stop_clip_video_player_async();
                                self.clips_ui.editor = None;
                                self.clips_ui.show_settings = false;
                                self.active_category = AppCategory::Soundboard;
                                self.soundboard_tab = SoundboardTab::Studio;
                                self.studio_preview.stop();
                                self.studio_ui.busy = true;
                                self.studio_ui.progress = 0.4;
                                self.studio_ui.error_msg.clear();
                                self.studio_ui.status_msg =
                                    "Loading clip audio into Soundboard Studio...".into();
                                let q = self.studio_bg_queue.clone();
                                let ctx_c = ctx.clone();
                                let _ = std::thread::Builder::new()
                                    .name("jimpee-clip-to-studio".into())
                                    .spawn(move || {
                                        match load_local_media(&path) {
                                            Ok(m) => q.lock().push(StudioBgMsg::MediaLoaded(m)),
                                            Err(e) => q.lock().push(StudioBgMsg::Error(e)),
                                        }
                                        ctx_c.request_repaint();
                                    });
                            }
                            ClipsEvent::RevealClip(path) => reveal_clip_in_explorer(&path),
                            ClipsEvent::DeleteClip(path) => match delete_clip_file(&path) {
                                Ok(()) => {
                                    self.clips_ui.clips.retain(|c| c.path != path);
                                    self.clips_ui.prune_thumbs();
                                    self.clips_ui.status_msg = "Clip deleted.".into();
                                }
                                Err(e) => self.clips_ui.error_msg = e,
                            },
                            ClipsEvent::DragDropClipToDiscord(_)
                            | ClipsEvent::CopyClipFileToClipboard(_)
                            | ClipsEvent::CloseDropPopup => {}
                        }
                    }
                }
                AppCategory::Soundboard => match self.soundboard_tab {
                    SoundboardTab::Pads => {
                    let sb_events = {
                        let mut cfg = self.config.lock();
                        render_soundboard_view(
                            ui,
                            &mut self.soundboard_ui,
                            &mut cfg.soundboard,
                            &self.sb_runtime,
                            &self.apo_status,
                            &self.driver_feedback,
                        )
                    };
                    for ev in sb_events {
                        match ev {
                            SoundboardEvent::AddSoundsDialog => {
                                let slot = self.picked_sound_paths.clone();
                                let ctx_c = ctx.clone();
                                let _ = std::thread::Builder::new()
                                    .name("jimpee-file-picker".into())
                                    .spawn(move || {
                                        let files = pick_sound_files();
                                        if !files.is_empty() {
                                            slot.lock().extend(files);
                                            ctx_c.request_repaint();
                                        }
                                    });
                            }
                            SoundboardEvent::PlayClip(clip) => {
                                self.sync_soundboard_settings();
                                self.soundboard.play_clip(clip);
                            }
                            SoundboardEvent::StopAll => {
                                self.soundboard.stop_all();
                            }
                            SoundboardEvent::SettingsChanged => {
                                self.sync_soundboard_settings();
                                self.last_save_request = Some(Instant::now());
                            }
                            SoundboardEvent::HotkeysChanged => {
                                self.sync_soundboard_settings();
                                self.last_save_request = Some(Instant::now());
                                self.reload_hotkeys(ctx);
                            }
                            SoundboardEvent::RemoveClip(path) => {
                                self.soundboard.evict_cached_path(&path);
                                self.last_save_request = Some(Instant::now());
                                self.reload_hotkeys(ctx);
                            }
                            SoundboardEvent::ReattachApo => {
                                self.run_install_mic_apo(ctx);
                            }
                        }
                    }
                    }
                    SoundboardTab::Studio => {
                    let rec_state = self
                        .studio_recorder
                        .as_ref()
                        .map(|r| r.state())
                        .unwrap_or_default();
                    let st_events = render_studio_view(
                        ui,
                        &mut self.studio_ui,
                        &self.studio_tools,
                        &self.studio_preview_state,
                        &rec_state,
                    );
                    for ev in st_events {
                        match ev {
                            StudioEvent::InstallTools => {
                                self.studio_ui.busy = true;
                                self.studio_ui.progress = 0.08;
                                self.studio_ui.error_msg.clear();
                                self.studio_ui.status_msg =
                                    "Downloading portable yt-dlp & FFmpeg...".into();
                                let q = self.studio_bg_queue.clone();
                                let cq = self.clips_bg_queue.clone();
                                let cfg_snap = self.config.lock().clone();
                                let ctx_c = ctx.clone();
                                let _ = std::thread::Builder::new()
                                    .name("jimpee-studio-tools".into())
                                    .spawn(move || {
                                        let res = install_studio_tools(|m| {
                                            q.lock().push(StudioBgMsg::Progress(0.4, m));
                                            ctx_c.request_repaint();
                                        });
                                        match res {
                                            Ok(st) => {
                                                let desk = cfg_snap
                                                    .channels
                                                    .get(&ChannelId::Master)
                                                    .and_then(|c| c.device_id.clone());
                                                let mic = cfg_snap
                                                    .channels
                                                    .get(&ChannelId::Mic)
                                                    .and_then(|c| c.device_id.clone());
                                                let recorder = Arc::new(ClipRecorder::new(
                                                    &cfg_snap.clips,
                                                    desk,
                                                    mic,
                                                ));
                                                cq.lock().push(ClipsBgMsg::ToolsReady {
                                                    status: st,
                                                    recorder,
                                                    message: "yt-dlp & FFmpeg installed cleanly!"
                                                        .into(),
                                                });
                                            }
                                            Err(e) => q.lock().push(StudioBgMsg::Error(e)),
                                        }
                                        ctx_c.request_repaint();
                                    });
                            }
                            StudioEvent::OpenChromeExtension => {
                                open_url_in_browser("https://chromewebstore.google.com/detail/get-cookiestxt-locally/cclelndahbckbenkjhflpdbgdldlbecc");
                            }
                            StudioEvent::StartPcRecord => {
                                self.studio_preview.stop();
                                self.studio_ui.error_msg.clear();
                                self.studio_ui.last_exported_to_sb = false;
                                self.studio_ui.status_msg =
                                    "Recording PC / Chrome audio live — play your YouTube/TikTok sound now, then click Stop!"
                                        .into();
                                let mon_dev = self
                                    .config
                                    .lock()
                                    .channels
                                    .get(&ChannelId::Master)
                                    .and_then(|c| c.device_id.clone());
                                self.studio_recorder = Some(StudioLoopbackRecorder::start(mon_dev));
                            }
                            StudioEvent::StopPcRecord => {
                                if let Some(rec) = self.studio_recorder.take() {
                                    self.studio_ui.busy = true;
                                    self.studio_ui.progress = 0.6;
                                    self.studio_ui.status_msg =
                                        "Building waveform from your PC recording...".into();
                                    let q = self.studio_bg_queue.clone();
                                    let ctx_c = ctx.clone();
                                    let _ = std::thread::Builder::new()
                                        .name("jimpee-studio-rec-finish".into())
                                        .spawn(move || {
                                            match rec.stop_and_build_media() {
                                                Ok(media) => q
                                                    .lock()
                                                    .push(StudioBgMsg::MediaLoaded(media)),
                                                Err(e) => q.lock().push(StudioBgMsg::Error(e)),
                                            }
                                            ctx_c.request_repaint();
                                        });
                                }
                            }
                            StudioEvent::PickCookiesFile => {
                                let q = self.studio_bg_queue.clone();
                                let ctx_c = ctx.clone();
                                let _ = std::thread::Builder::new()
                                    .name("jimpee-pick-cookies".into())
                                    .spawn(move || {
                                        if let Some(src) = pick_cookies_txt_file() {
                                            let dst = saved_cookies_txt_path();
                                            match std::fs::copy(&src, &dst) {
                                                Ok(_) => q.lock().push(StudioBgMsg::CookiesLoaded),
                                                Err(e) => q.lock().push(StudioBgMsg::Error(
                                                    format!("Could not save cookies.txt: {e}"),
                                                )),
                                            }
                                            ctx_c.request_repaint();
                                        }
                                    });
                            }
                            StudioEvent::DownloadYouTube {
                                url,
                                cookies_browser,
                            } => {
                                self.studio_preview.stop();
                                self.studio_ui.busy = true;
                                self.studio_ui.progress = 0.05;
                                self.studio_ui.error_msg.clear();
                                self.studio_ui.last_exported_to_sb = false;
                                self.studio_ui.status_msg = "Downloading YouTube audio...".into();
                                let resolved_cookies = match cookies_browser.as_deref() {
                                    Some("file") => Some(format!(
                                        "file:{}",
                                        saved_cookies_txt_path().to_string_lossy()
                                    )),
                                    Some(other) => Some(other.to_string()),
                                    None => None,
                                };
                                let q = self.studio_bg_queue.clone();
                                let ctx_c = ctx.clone();
                                let _ = std::thread::Builder::new()
                                    .name("jimpee-yt-download".into())
                                    .spawn(move || {
                                        let q_prog = q.clone();
                                        let ctx_p = ctx_c.clone();
                                        let res = download_youtube_media(
                                            &url,
                                            false,
                                            resolved_cookies.as_deref(),
                                            move |p, m| {
                                                q_prog.lock().push(StudioBgMsg::Progress(p, m));
                                                ctx_p.request_repaint();
                                            },
                                        );
                                        match res {
                                            Ok(media) => {
                                                q.lock().push(StudioBgMsg::MediaLoaded(media))
                                            }
                                            Err(e) => q.lock().push(StudioBgMsg::Error(e)),
                                        }
                                        ctx_c.request_repaint();
                                    });
                            }
                            StudioEvent::OpenLocalFile => {
                                self.studio_preview.stop();
                                let q = self.studio_bg_queue.clone();
                                let ctx_c = ctx.clone();
                                let _ = std::thread::Builder::new()
                                    .name("jimpee-studio-open".into())
                                    .spawn(move || {
                                        if let Some(path) = pick_studio_media_file() {
                                            q.lock().push(StudioBgMsg::Loading(
                                                "Decoding audio waveform...".into(),
                                            ));
                                            ctx_c.request_repaint();
                                            match load_local_media(&path) {
                                                Ok(m) => {
                                                    q.lock().push(StudioBgMsg::MediaLoaded(m))
                                                }
                                                Err(e) => q.lock().push(StudioBgMsg::Error(e)),
                                            }
                                            ctx_c.request_repaint();
                                        }
                                    });
                            }
                            StudioEvent::PlayPreview => {
                                if let Some(media) = &self.studio_ui.loaded {
                                    let mon_dev = self
                                        .config
                                        .lock()
                                        .channels
                                        .get(&ChannelId::Master)
                                        .and_then(|c| c.device_id.clone());
                                    self.studio_preview.play_selection(
                                        media,
                                        &self.studio_ui.params,
                                        mon_dev,
                                    );
                                }
                            }
                            StudioEvent::StopPreview => {
                                self.studio_preview.stop();
                            }
                            StudioEvent::AddToSoundboard { clip_name } => {
                                if let Some(media) = self.studio_ui.loaded.clone() {
                                    let params = self.studio_ui.params.clone();
                                    self.studio_ui.busy = true;
                                    self.studio_ui.progress = 0.5;
                                    self.studio_ui.status_msg =
                                        "Rendering clip for Soundboard...".into();
                                    let q = self.studio_bg_queue.clone();
                                    let ctx_c = ctx.clone();
                                    let _ = std::thread::Builder::new()
                                        .name("jimpee-sb-export".into())
                                        .spawn(move || {
                                            match export_clip_for_soundboard(
                                                &media,
                                                &params,
                                                &clip_name,
                                            ) {
                                                Ok(wav_path) => q.lock().push(
                                                    StudioBgMsg::ExportedToSoundboard {
                                                        clip_name,
                                                        wav_path,
                                                    },
                                                ),
                                                Err(e) => q.lock().push(StudioBgMsg::Error(e)),
                                            }
                                            ctx_c.request_repaint();
                                        });
                                }
                            }
                            StudioEvent::ExportMp3 { clip_name } => {
                                if let Some(media) = self.studio_ui.loaded.clone() {
                                    let params = self.studio_ui.params.clone();
                                    self.studio_ui.busy = true;
                                    self.studio_ui.progress = 0.5;
                                    self.studio_ui.status_msg = "Exporting MP3...".into();
                                    let q = self.studio_bg_queue.clone();
                                    let ctx_c = ctx.clone();
                                    let _ = std::thread::Builder::new()
                                        .name("jimpee-mp3-export".into())
                                        .spawn(move || {
                                            match export_clip_mp3(&media, &params, &clip_name) {
                                                Ok(path) => {
                                                    q.lock().push(StudioBgMsg::ExportedFile(path))
                                                }
                                                Err(e) => q.lock().push(StudioBgMsg::Error(e)),
                                            }
                                            ctx_c.request_repaint();
                                        });
                                }
                            }
                            StudioEvent::GoToSoundboard => {
                                self.studio_preview.stop();
                                self.active_category = AppCategory::Soundboard;
                                self.soundboard_tab = SoundboardTab::Pads;
                            }
                        }
                    }
                    }
                }
                AppCategory::Audio => match self.active_tab {
                ActiveTab::Mixer => {
                    let events = {
                        let mut cfg = self.config.lock();
                        render_mixer_view(
                            ui,
                            &mut self.mixer_ui,
                            &mut cfg,
                            &self.devices,
                            &self.sessions,
                            &self.meters,
                            &self.presets,
                        )
                    };

                    for ev in events {
                        match ev {
                            MixerEvent::ConfigChanged { restart_engine } => {
                                if restart_engine {
                                    self.sync_soundboard_settings();
                                    self.sync_clip_recorder(true);
                                }
                                self.sync_audio(ctx, restart_engine);
                            }
                            MixerEvent::SetDefaultOutput(dev_id) => {
                                let _ = std::thread::spawn(move || {
                                    if let Err(e) = audio_windows::set_default_audio_endpoint(&dev_id) {
                                        log::warn!("Failed to switch Windows default output: {e}");
                                    }
                                });
                            }
                            MixerEvent::ApplyPreset(ch, id) => self.apply_preset_by_id(ctx, ch, &id),
                            MixerEvent::RouteApp {
                                pid,
                                process_name,
                                channel,
                            } => {
                                let key = process_name.to_lowercase();
                                if let Some(ch) = channel {
                                    // The routing worker moves the app to the channel's output.
                                    self.config.lock().app_routes.insert(key, ch);
                                } else {
                                    self.config.lock().app_routes.remove(&key);
                                    let release_to = self
                                        .engine
                                        .try_lock()
                                        .and_then(|e| release_endpoint(&e.plan(), &self.devices));
                                    release_app(self.config.clone(), pid, key, release_to);
                                }
                                self.sync_audio(ctx, false);
                                self.session_refresh_req.store(true, Ordering::Release);
                            }
                            MixerEvent::OpenChannel(ch) => {
                                if ch == ChannelId::Master {
                                    self.show_settings = true;
                                    self.show_bug_report = false;
                                } else {
                                    self.active_tab = ActiveTab::from_channel(ch);
                                }
                            }
                        }
                    }
                }
                ActiveTab::Mic => {
                    let preset_name = self
                        .config
                        .lock()
                        .channels
                        .get(&ChannelId::Mic)
                        .map(|c| c.preset_name.clone())
                        .unwrap_or_else(|| "Custom".into());
                    let ev = {
                        let mut cfg = self.config.lock();
                        render_mic_view(
                            ui,
                            &mut self.mic_ui,
                            &mut cfg.mic_dsp,
                            &self.meters,
                            &self.apo_status,
                            &self.driver_feedback,
                            &self.presets,
                            &preset_name,
                        )
                    };
                    if let Some(e) = ev {
                        match e {
                            MicViewEvent::DspChanged => {
                                self.sync_audio(ctx, false);
                            }
                            MicViewEvent::EqChanged => {
                                self.config
                                    .lock()
                                    .channels
                                    .entry(ChannelId::Mic)
                                    .or_default()
                                    .preset_name = "Custom".into();
                                self.sync_audio(ctx, false);
                            }
                            MicViewEvent::ApplyPreset(id) => {
                                self.apply_preset_by_id(ctx, ChannelId::Mic, &id)
                            }
                            MicViewEvent::SavePreset(name) => {
                                self.save_custom_preset(ctx, ChannelId::Mic, name)
                            }
                            MicViewEvent::InstallMicApo => self.run_install_mic_apo(ctx),
                            MicViewEvent::UninstallMicApo => self.run_uninstall_mic_apo(ctx),
                        }
                    }
                }
                tab => {
                    let ch = match tab {
                        ActiveTab::Game => ChannelId::Game,
                        ActiveTab::Chat => ChannelId::Chat,
                        ActiveTab::Media => ChannelId::Media,
                        ActiveTab::Aux => ChannelId::Aux,
                        _ => ChannelId::Game,
                    };
                    let preset_name = self
                        .config
                        .lock()
                        .channels
                        .get(&ch)
                        .map(|c| c.preset_name.clone())
                        .unwrap_or_else(|| "Custom".into());
                    let eq_state = self.channel_eq_states.entry(ch).or_default();
                    let ev = {
                        let mut cfg = self.config.lock();
                        let dsp = cfg.channel_dsp.entry(ch).or_default();
                        render_channel_dsp_view(
                            ui,
                            eq_state,
                            ch,
                            dsp,
                            &self.driver_status,
                            &self.meters,
                            &self.presets,
                            &preset_name,
                        )
                    };
                    if let Some(e) = ev {
                        match e {
                            ChannelViewEvent::DspChanged => {
                                self.sync_audio(ctx, false);
                            }
                            ChannelViewEvent::EqChanged => {
                                self.config.lock().channels.entry(ch).or_default().preset_name =
                                    "Custom".into();
                                self.sync_audio(ctx, false);
                            }
                            ChannelViewEvent::ApplyPreset(id) => {
                                self.apply_preset_by_id(ctx, ch, &id)
                            }
                            ChannelViewEvent::SavePreset(name) => {
                                self.save_custom_preset(ctx, ch, name)
                            }
                            ChannelViewEvent::OpenSettings => {
                                self.show_settings = true;
                                self.show_bug_report = false;
                            }
                        }
                    }
                }
            }});

        // Floating Always-On-Top "Drop to Discord" Popup Window (Native Windows DoDragDrop + Ctrl+V!)
        let popup_events = render_discord_drop_popup_viewport(ctx, &mut self.clips_ui);
        for ev in popup_events {
            match ev {
                ClipsEvent::DragDropClipToDiscord(path) => {
                    if !self.native_drag_busy.swap(true, Ordering::AcqRel) {
                        let busy = self.native_drag_busy.clone();
                        let cq = self.clips_bg_queue.clone();
                        let ctx_c = ctx.clone();
                        let _ = std::thread::Builder::new()
                            .name("jimpee-native-drag".into())
                            .spawn(move || {
                                let msg = match start_native_file_drag(&path) {
                                    Ok(true) => "Dropped cleanly into target app!".into(),
                                    Ok(false) => {
                                        "Drag cancelled — drag onto Discord or click Copy File."
                                            .into()
                                    }
                                    Err(e) => e,
                                };
                                cq.lock().push(ClipsBgMsg::DropPopupFeedback(msg));
                                busy.store(false, Ordering::Release);
                                ctx_c.request_repaint();
                            });
                    }
                }
                ClipsEvent::CopyClipFileToClipboard(path) => {
                    let res = copy_file_to_clipboard(&path);
                    if let Some(pop) = &mut self.clips_ui.drop_popup {
                        pop.feedback = match res {
                            Ok(()) => "Copied! Press Ctrl+V directly in Discord.".into(),
                            Err(e) => e,
                        };
                    }
                }
                ClipsEvent::RevealClip(path) => reveal_clip_in_explorer(&path),
                ClipsEvent::CloseDropPopup => {
                    self.clips_ui.drop_popup = None;
                }
                _ => {}
            }
        }

        // Bug Report Floating Modal
        let bug_actions =
            render_bug_report_modal(ctx, &mut self.show_bug_report, &mut self.bug_report_ui);
        for act in bug_actions {
            match act {
                BugReportAction::RefreshDiagnostics => {
                    self.bug_report_ui.error_feedback.clear();
                    self.bug_report_ui.feedback = "Collecting system & audio diagnostics...".into();
                    self.request_diagnostics_refresh(ctx);
                }
                BugReportAction::SubmitDirect(payload) => {
                    if !self.bug_report_ui.submitting {
                        self.bug_report_ui.submitting = true;
                        self.bug_report_ui.error_feedback.clear();
                        self.bug_report_ui.last_submitted_issue = None;
                        self.bug_report_ui.feedback =
                            "Sending bug report (no login required)...".into();
                        let slot = self.bug_submit_bg_result.clone();
                        let ctx_b = ctx.clone();
                        let hid_b = self.window_hidden.clone();
                        let min_b = self.window_minimized.clone();
                        let _ = std::thread::Builder::new()
                            .name("jimpee-bug-report-submit".into())
                            .spawn(move || {
                                let res = submit_bug_report_default(&payload);
                                *slot.lock() = Some(res);
                                wake_ui_if_visible(&ctx_b, &hid_b, &min_b);
                            });
                    }
                }
                BugReportAction::OpenIssueUrl(url) => {
                    open_url_in_browser(&url);
                }
                BugReportAction::OpenGitHubIssue {
                    url,
                    full_markdown,
                    truncated,
                } => {
                    self.bug_report_ui.error_feedback.clear();
                    open_url_in_browser(&url);
                    if truncated {
                        ctx.copy_text(full_markdown);
                        self.bug_report_ui.feedback =
                            "Opened GitHub Issue in browser (full report also copied to clipboard — press Ctrl+V if needed).".into();
                    } else {
                        self.bug_report_ui.feedback =
                            "Opened pre-filled GitHub Issue in your browser! Click 'Create' on GitHub to submit.".into();
                    }
                }
                BugReportAction::CopyMarkdown(md) => {
                    self.bug_report_ui.error_feedback.clear();
                    ctx.copy_text(md);
                    self.bug_report_ui.feedback =
                        "Full diagnostic report copied to clipboard.".into();
                }
            }
        }

        // Settings Floating Modal
        let settings_actions = {
            let mut cfg = self.config.lock();
            render_settings_modal(
                ctx,
                &mut self.show_settings,
                &mut cfg,
                &self.devices,
                &self.driver_status,
                &self.apo_status,
                &self.driver_feedback,
                &mut self.updater_ui,
            )
        };

        for act in settings_actions {
            match act {
                SettingsAction::ConfigChanged { restart_engine } => {
                    self.sync_soundboard_settings();
                    self.sync_audio(ctx, restart_engine);
                }
                SettingsAction::HotkeysChanged => {
                    self.sync_audio(ctx, false);
                    self.reload_hotkeys(ctx);
                }
                SettingsAction::InstallDrivers => self.run_install_virtual_drivers(ctx),
                SettingsAction::InstallMicApo => self.run_install_mic_apo(ctx),
                SettingsAction::UninstallMicApo => self.run_uninstall_mic_apo(ctx),
                SettingsAction::RefreshDevices => self.run_refresh_devices(ctx),
                SettingsAction::CheckForUpdates => {
                    self.updater_ui.status = UpdateUiStatus::Checking;
                    self.updater_ui.checking = true;
                    self.updater_ui.error_text.clear();
                    self.updater_ui.status_text = "Checking GitHub Releases...".into();
                    let uq = self.update_bg_queue.clone();
                    let ctx_u = ctx.clone();
                    let _ = std::thread::Builder::new()
                        .name("jimpee-update-check".into())
                        .spawn(move || {
                            let res = check_for_updates(GITHUB_REPO, CURRENT_VERSION);
                            uq.lock().push(UpdateBgMsg::CheckDone(res));
                            ctx_u.request_repaint();
                        });
                }
                SettingsAction::InstallUpdate => {
                    if let Some(info) = self.updater_ui.available.clone() {
                        self.updater_ui.status = UpdateUiStatus::Applying;
                        self.updater_ui.applying = true;
                        self.updater_ui.progress = 0.08;
                        self.updater_ui.error_text.clear();
                        self.updater_ui.status_text =
                            format!("Starting update to v{}...", info.latest_version);
                        let uq = self.update_bg_queue.clone();
                        let ctx_u = ctx.clone();
                        let _ = std::thread::Builder::new()
                            .name("jimpee-update-apply".into())
                            .spawn(move || {
                                let uq_p = uq.clone();
                                let ctx_p = ctx_u.clone();
                                let res = download_and_apply_update(&info, move |p, txt| {
                                    uq_p.lock().push(UpdateBgMsg::ApplyProgress(p, txt));
                                    ctx_p.request_repaint();
                                });
                                match res {
                                    Ok(()) => uq.lock().push(UpdateBgMsg::ApplyReadyToQuit),
                                    Err(e) => uq.lock().push(UpdateBgMsg::ApplyError(e)),
                                }
                                ctx_u.request_repaint();
                            });
                    }
                }
                SettingsAction::OpenReleasesPage => {
                    let url = self
                        .updater_ui
                        .available
                        .as_ref()
                        .map(|u| u.html_url.clone())
                        .unwrap_or_else(|| format!("https://github.com/{GITHUB_REPO}/releases"));
                    open_url_in_browser(&url);
                }
                SettingsAction::ToggleStartWithWindows(enabled) => {
                    let uq = self.update_bg_queue.clone();
                    let ctx_u = ctx.clone();
                    let _ = std::thread::Builder::new()
                        .name("jimpee-startup-reg-set".into())
                        .spawn(move || {
                            if let Err(e) = set_start_with_windows(enabled) {
                                let actual = is_start_with_windows_enabled();
                                uq.lock()
                                    .push(UpdateBgMsg::StartWithWindowsError(e, actual));
                                ctx_u.request_repaint();
                            }
                        });
                }
                SettingsAction::OpenSetupWizard => {
                    self.show_settings = false;
                    self.show_bug_report = false;
                    self.stop_clip_video_player_async();
                    self.studio_preview.stop();
                    if let Some(ed) = &mut self.clips_ui.editor {
                        ed.is_playing = false;
                    }
                    let cfg_snap = self.config.lock().clone();
                    self.setup_ui = SetupUiState::from_config(
                        &cfg_snap,
                        &self.devices,
                        self.updater_ui.start_with_windows,
                        true,
                    );
                    self.request_studio_tools_check(ctx);
                    self.show_setup = true;
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum SidebarIcon {
    Audio,
    Soundboard,
    Clips(bool),
}

fn draw_sidebar_item(ui: &mut egui::Ui, label: &str, active: bool, icon: SidebarIcon) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(68.0, 58.0), Sense::click());
    let p = ui.painter();

    let bg = if active {
        Color32::from_rgba_unmultiplied(10, 132, 255, 24)
    } else if resp.hovered() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 10)
    } else {
        Color32::TRANSPARENT
    };
    p.rect_filled(rect, CornerRadius::same(10), bg);

    // Crisp left vertical accent bar (GG-inspired structure, Apple blue sober styling)
    if active {
        let bar = Rect::from_min_max(
            pos2(rect.min.x, rect.min.y + 10.0),
            pos2(rect.min.x + 3.0, rect.max.y - 10.0),
        );
        p.rect_filled(bar, CornerRadius::same(2), ACCENT_BLUE);
    }

    let fg = if active {
        Color32::WHITE
    } else if resp.hovered() {
        TEXT_PRIMARY
    } else {
        TEXT_SECONDARY
    };

    let ic = pos2(rect.center().x, rect.min.y + 22.0);
    match icon {
        SidebarIcon::Audio => {
            // 3 vertical mixer faders vector icon
            let stroke = Stroke::new(1.6_f32, fg);
            for (dx, ky) in [(-7.0_f32, -2.5_f32), (0.0, 3.0), (7.0, -4.0)] {
                p.line_segment(
                    [pos2(ic.x + dx, ic.y - 8.0), pos2(ic.x + dx, ic.y + 8.0)],
                    stroke,
                );
                p.circle_filled(
                    pos2(ic.x + dx, ic.y + ky),
                    2.5,
                    if active { ACCENT_BLUE } else { fg },
                );
                p.circle_stroke(pos2(ic.x + dx, ic.y + ky), 2.5, Stroke::new(1.0_f32, fg));
            }
        }
        SidebarIcon::Soundboard => {
            // 2x2 soundpad grid vector icon
            let pad_sz = vec2(6.5, 6.5);
            let offsets = [(-4.8, -4.8), (4.8, -4.8), (-4.8, 4.8), (4.8, 4.8)];
            for (i, (dx, dy)) in offsets.iter().enumerate() {
                let r = Rect::from_center_size(pos2(ic.x + dx, ic.y + dy), pad_sz);
                if active && i == 1 {
                    p.rect_filled(r, CornerRadius::same(2), ACCENT_BLUE);
                } else {
                    p.rect_stroke(
                        r,
                        CornerRadius::same(2),
                        Stroke::new(1.5_f32, fg),
                        egui::StrokeKind::Inside,
                    );
                }
            }
        }
        SidebarIcon::Clips(is_live) => {
            // Crisp instant-replay camera / record emblem with live green indicator when buffering
            let r = 8.0_f32;
            p.circle_stroke(ic, r, Stroke::new(1.6_f32, fg));
            let dot_col = if is_live {
                ACCENT_GREEN
            } else if active {
                ACCENT_BLUE
            } else {
                fg
            };
            p.circle_filled(ic, 3.6, dot_col);
        }
    }

    p.text(
        pos2(rect.center().x, rect.max.y - 12.0),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(10.3),
        fg,
    );

    resp.clicked()
}

fn main() -> eframe::Result<()> {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .try_init();

    let mut args = std::env::args().skip(1);
    let mut capture_dir: Option<std::path::PathBuf> = None;
    let mut force_setup = false;
    while let Some(arg) = args.next() {
        if arg == "--capture-previews" {
            if let Some(dir) = args.next() {
                capture_dir = Some(std::path::PathBuf::from(dir));
            }
        } else if arg == "--setup" {
            force_setup = true;
        }
    }

    let single_instance = if capture_dir.is_none() {
        match SingleInstanceGuard::acquire_or_signal() {
            SingleInstanceStatus::Primary(guard) => Some(guard),
            SingleInstanceStatus::SignaledExisting => {
                // Already running in background/tray — we just signaled it to restore & focus!
                return Ok(());
            }
        }
    } else {
        None
    };

    let icon_rgba = generate_icon_rgba(32);
    let icon_data = egui::IconData {
        rgba: icon_rgba,
        width: 32,
        height: 32,
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("JIMPEE")
            .with_inner_size([1200.0, 740.0])
            .with_min_inner_size([840.0, 560.0])
            .with_icon(icon_data),
        ..Default::default()
    };

    let mut guard_slot = single_instance;
    eframe::run_native(
        "JIMPEE",
        options,
        Box::new(move |cc| {
            Ok(Box::new(JimpeeApp::new(
                cc,
                capture_dir,
                force_setup,
                guard_slot.take(),
            )))
        }),
    )
}
