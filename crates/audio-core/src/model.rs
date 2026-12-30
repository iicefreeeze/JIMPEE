use audio_dsp::{
    ChannelDspConfig, MicDspConfig, MicTelemetry, ParametricEqConfig, DEFAULT_BAND_FREQS,
    EQ_BAND_COUNT,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[inline]
fn clamp_finite(val: f32, min: f32, max: f32, default: f32) -> f32 {
    if val.is_finite() {
        val.clamp(min, max)
    } else {
        default
    }
}

fn sanitize_eq_config(eq: &mut ParametricEqConfig) {
    for (i, band) in eq.bands.iter_mut().enumerate() {
        let default_freq = DEFAULT_BAND_FREQS[i.min(EQ_BAND_COUNT - 1)];
        let default_q = if i == 0 || i == EQ_BAND_COUNT - 1 {
            0.707
        } else {
            1.0
        };
        band.freq_hz = clamp_finite(band.freq_hz, 16.0, 24_000.0, default_freq);
        band.gain_db = clamp_finite(band.gain_db, -24.0, 24.0, 0.0);
        band.q = clamp_finite(band.q, 0.1, 18.0, default_q);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelId {
    Master,
    Game,
    Chat,
    Media,
    Aux,
    Mic,
}

impl ChannelId {
    pub const ALL: [ChannelId; 6] = [
        ChannelId::Master,
        ChannelId::Game,
        ChannelId::Chat,
        ChannelId::Media,
        ChannelId::Aux,
        ChannelId::Mic,
    ];

    pub const PLAYBACK_CHANNELS: [ChannelId; 4] = [
        ChannelId::Game,
        ChannelId::Chat,
        ChannelId::Media,
        ChannelId::Aux,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            ChannelId::Master => "MASTER",
            ChannelId::Game => "GAME",
            ChannelId::Chat => "CHAT",
            ChannelId::Media => "MEDIA",
            ChannelId::Aux => "AUX",
            ChannelId::Mic => "MIC",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelMixState {
    /// Personal / primary volume (0.0 ..= 1.0)
    pub volume: f32,
    pub muted: bool,
    /// Streamer Mode secondary mix volume (0.0 ..= 1.0)
    pub stream_volume: f32,
    pub stream_muted: bool,
    /// Physical output device ID (or input device ID for Mic). None = system default.
    pub device_id: Option<String>,
    /// When true on playback channels, follows Master output device.
    pub linked_output: bool,
    /// Bound virtual audio endpoint ID used for DSP capture (or processed Mic output).
    pub virtual_endpoint_id: Option<String>,
    /// Active preset name
    pub preset_name: String,
}

impl Default for ChannelMixState {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
            stream_volume: 1.0,
            stream_muted: false,
            device_id: None,
            linked_output: true,
            virtual_endpoint_id: None,
            preset_name: "Custom".to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamerModeConfig {
    pub enabled: bool,
    pub personal_device_id: Option<String>,
    pub stream_device_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    pub enabled: bool,
    pub chatmix_game: String,
    pub chatmix_chat: String,
    pub mic_mute: String,
    pub master_mute: String,
    pub streamer_mode: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            chatmix_game: "Ctrl+Alt+Left".to_string(),
            chatmix_chat: "Ctrl+Alt+Right".to_string(),
            mic_mute: "Ctrl+Alt+M".to_string(),
            master_mute: "Ctrl+Alt+Shift+M".to_string(),
            streamer_mode: "Ctrl+Alt+S".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EqPreset {
    pub id: String,
    pub name: String,
    pub category: String,
    pub built_in: bool,
    pub eq: ParametricEqConfig,
}

impl Default for EqPreset {
    fn default() -> Self {
        Self {
            id: "custom".to_string(),
            name: "Custom".to_string(),
            category: "all".to_string(),
            built_in: false,
            eq: ParametricEqConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoundClip {
    pub id: String,
    pub name: String,
    pub path: String,
    #[serde(default = "default_clip_volume")]
    pub volume: f32,
    #[serde(default)]
    pub hotkey: String,
    #[serde(default)]
    pub color_index: u8,
}

fn default_clip_volume() -> f32 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SoundboardConfig {
    /// Gain sent directly into the mic APO (POST-AI-NC / POST-GATE): 0.0 ..= 1.5
    pub mic_volume: f32,
    /// Local headphone monitoring volume: 0.0 ..= 1.0
    pub monitor_volume: f32,
    pub monitor_enabled: bool,
    /// Allow multiple clips to overlap simultaneously (false = single-shot, stops previous)
    pub overlap_sounds: bool,
    /// Automatically normalize decoded soundboard clips (MP3/WAV/etc.) to a consistent loudness (-14 dBFS RMS, peak-safe)
    #[serde(default = "default_true_bool")]
    pub normalize_volume: bool,
    #[serde(default)]
    pub stop_hotkey: String,
    #[serde(default)]
    pub clips: Vec<SoundClip>,
}

impl Default for SoundboardConfig {
    fn default() -> Self {
        Self {
            mic_volume: 0.85,
            monitor_volume: 0.70,
            monitor_enabled: true,
            overlap_sounds: false,
            normalize_volume: true,
            stop_hotkey: "Ctrl+Alt+X".to_string(),
            clips: Vec::new(),
        }
    }
}

fn default_encoder_preference() -> String {
    "auto".to_string()
}

fn default_video_codec() -> String {
    "h264".to_string()
}

fn default_bookmark_hotkey() -> String {
    "Ctrl+Alt+F9".to_string()
}

/// When Instant Replay keeps the last moments ready to save
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum ReplayMode {
    /// From the moment a game opens until it has really quit
    #[default]
    WhileGameOpen,
    /// All the time, desktop included
    Always,
}

/// Where the last moments are kept until a clip is saved
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum ReplayStorage {
    #[default]
    Memory,
    Disk,
}

/// Bumped when saved clip settings need a one-time change, see `ClipsConfig::upgrade`
const CLIPS_SETTINGS_REV: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipsConfig {
    /// Which one-time changes these settings already went through (0 = saved before they existed)
    #[serde(default)]
    pub settings_rev: u32,
    /// Whether Instant Replay is turned on
    pub enabled: bool,
    /// Ready only while a game is open, or always
    pub replay_mode: ReplayMode,
    /// Keep the last moments in memory or on disk
    pub replay_storage: ReplayStorage,
    /// Programs the user marked as "Not a game" (lowercase file names)
    pub not_games: Vec<String>,
    /// Replay buffer duration in seconds (15, 30, 60, 120)
    pub buffer_seconds: u32,
    /// Capture frame rate (30 or 60)
    pub fps: u32,
    /// Target height (0 = Native monitor resolution, 1080 = 1080p, 720 = 720p)
    pub max_height: u32,
    /// Video quality preset ("High", "Balanced", "Compact")
    pub quality: String,
    /// Preferred video encoder ("auto", "nvenc", "amf", "qsv", "cpu")
    #[serde(default = "default_encoder_preference")]
    pub encoder_preference: String,
    /// Video codec ("h264", "hevc", "av1")
    #[serde(default = "default_video_codec")]
    pub video_codec: String,
    /// Record Game/Desktop and Microphone into separate audio tracks inside clips
    #[serde(default = "default_true_bool")]
    pub separate_audio_tracks: bool,
    /// Automatically detect the active game for clip naming and metadata
    #[serde(default = "default_true_bool")]
    pub auto_detect_game: bool,
    /// Show a non-intrusive toast overlay when saving a clip or bookmark
    #[serde(default = "default_true_bool")]
    pub show_save_overlay: bool,
    /// Show a pop-up when a game opens and Instant Replay starts
    pub show_ready_overlay: bool,
    /// Global hotkey to drop a highlight bookmark in the replay buffer (default: "Ctrl+Alt+F9")
    #[serde(default = "default_bookmark_hotkey")]
    pub bookmark_hotkey: String,
    /// Capture desktop / game audio via WASAPI Render Loopback
    pub capture_desktop_audio: bool,
    /// Capture processed microphone (Direct Mic APO + Soundboard)
    pub capture_mic_audio: bool,
    /// Desktop audio gain inside clips (0.0 ..= 1.5)
    pub desktop_volume: f32,
    /// Mic audio gain inside clips (0.0 ..= 1.5)
    pub mic_volume: f32,
    /// Play a subtle confirmation chime in headphones when a clip is saved
    pub save_sound: bool,
    /// Global hotkey to save the instant replay buffer (default: "Ctrl+G")
    pub save_hotkey: String,
    /// Output directory (empty = %USERPROFILE%\Videos\JIMPEE Clips)
    pub output_dir: String,
}

impl Default for ClipsConfig {
    fn default() -> Self {
        Self {
            settings_rev: CLIPS_SETTINGS_REV,
            enabled: false,
            replay_mode: ReplayMode::default(),
            replay_storage: ReplayStorage::default(),
            not_games: Vec::new(),
            buffer_seconds: 60,
            fps: 60,
            max_height: 1080,
            quality: "Balanced".to_string(),
            encoder_preference: default_encoder_preference(),
            video_codec: default_video_codec(),
            separate_audio_tracks: true,
            auto_detect_game: true,
            show_save_overlay: true,
            show_ready_overlay: true,
            bookmark_hotkey: default_bookmark_hotkey(),
            capture_desktop_audio: true,
            capture_mic_audio: true,
            desktop_volume: 1.0,
            mic_volume: 1.0,
            save_sound: true,
            save_hotkey: "Ctrl+G".to_string(),
            output_dir: String::new(),
        }
    }
}

impl ClipsConfig {
    pub fn is_not_game(&self, exe: &str) -> bool {
        let exe = exe.trim().to_ascii_lowercase();
        self.not_games.contains(&exe)
    }

    pub fn mark_not_game(&mut self, exe: &str) {
        self.not_games.push(exe.to_string());
        self.clean_not_games();
    }

    fn clean_not_games(&mut self) {
        let mut seen = HashSet::new();
        self.not_games = std::mem::take(&mut self.not_games)
            .into_iter()
            .map(|exe| exe.trim().to_ascii_lowercase())
            .filter(|exe| !exe.is_empty() && seen.insert(exe.clone()))
            .collect();
    }

    fn upgrade(&mut self) {
        // 30 s was the old default length, so it was rarely a choice: move it to the new one
        if self.settings_rev == 0 && self.buffer_seconds == 30 {
            self.buffer_seconds = 60;
        }
        self.settings_rev = CLIPS_SETTINGS_REV;
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum ClipAspectMode {
    #[default]
    Original,
    Vertical9x16Blur,
    Vertical9x16Crop,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClipBookmark {
    pub time_sec: f32,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClipSegment {
    pub start_sec: f32,
    pub end_sec: f32,
    pub speed: f32,
    pub enabled: bool,
}

impl Default for ClipSegment {
    fn default() -> Self {
        Self {
            start_sec: 0.0,
            end_sec: 0.0,
            speed: 1.0,
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClipAudioMix {
    pub game_volume: f32,
    pub mic_volume: f32,
    pub mute_game: bool,
    pub mute_mic: bool,
    pub fade_in_sec: f32,
    pub fade_out_sec: f32,
}

impl Default for ClipAudioMix {
    fn default() -> Self {
        Self {
            game_volume: 1.0,
            mic_volume: 1.0,
            mute_game: false,
            mute_mic: false,
            fade_in_sec: 0.0,
            fade_out_sec: 0.0,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClipNleProject {
    pub segments: Vec<ClipSegment>,
    pub audio_mix: ClipAudioMix,
    pub aspect_mode: ClipAspectMode,
    pub crop_x_offset: f32,
    pub video_fade_in_sec: f32,
    pub video_fade_out_sec: f32,
    pub bookmarks: Vec<ClipBookmark>,
}

impl ClipNleProject {
    /// Creates an unedited project spanning `[0.0, duration_sec]`.
    pub fn new_full(duration_sec: f32) -> Self {
        let dur = if duration_sec.is_finite() {
            duration_sec.max(0.0)
        } else {
            0.0
        };
        let segments = if dur > 0.0 {
            vec![ClipSegment {
                start_sec: 0.0,
                end_sec: dur,
                speed: 1.0,
                enabled: true,
            }]
        } else {
            Vec::new()
        };
        Self {
            segments,
            ..Self::default()
        }
    }

    /// Clamps bounds, speeds, volumes, fades, and crop offset; removes invalid segments;
    /// guarantees at least one enabled segment when `duration_sec > 0.0`; sorts bookmarks.
    pub fn sanitize(&mut self, duration_sec: f32) {
        let dur = if duration_sec.is_finite() {
            duration_sec.max(0.0)
        } else {
            0.0
        };

        self.audio_mix.game_volume = clamp_finite(self.audio_mix.game_volume, 0.0, 2.0, 1.0);
        self.audio_mix.mic_volume = clamp_finite(self.audio_mix.mic_volume, 0.0, 2.0, 1.0);
        self.audio_mix.fade_in_sec = clamp_finite(self.audio_mix.fade_in_sec, 0.0, 5.0, 0.0);
        self.audio_mix.fade_out_sec = clamp_finite(self.audio_mix.fade_out_sec, 0.0, 5.0, 0.0);

        self.crop_x_offset = clamp_finite(self.crop_x_offset, -1.0, 1.0, 0.0);
        self.video_fade_in_sec = clamp_finite(self.video_fade_in_sec, 0.0, 5.0, 0.0);
        self.video_fade_out_sec = clamp_finite(self.video_fade_out_sec, 0.0, 5.0, 0.0);

        for seg in &mut self.segments {
            seg.start_sec = clamp_finite(seg.start_sec, 0.0, dur, 0.0);
            seg.end_sec = clamp_finite(seg.end_sec, 0.0, dur, dur);
            seg.speed = clamp_finite(seg.speed, 0.25, 4.0, 1.0);
        }
        self.segments
            .retain(|seg| seg.end_sec > seg.start_sec + 0.05);
        self.segments
            .sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));

        if self.segments.is_empty() && dur > 0.0 {
            self.segments.push(ClipSegment {
                start_sec: 0.0,
                end_sec: dur,
                speed: 1.0,
                enabled: true,
            });
        } else if !self.segments.is_empty() && !self.segments.iter().any(|s| s.enabled) {
            self.segments[0].enabled = true;
        }

        for bm in &mut self.bookmarks {
            bm.time_sec = clamp_finite(bm.time_sec, 0.0, dur, 0.0);
        }
        self.bookmarks
            .sort_by(|a, b| a.time_sec.total_cmp(&b.time_sec));
    }

    /// Splits the segment containing `time_sec` into two segments if both halves are at least 0.15s.
    pub fn split_at(&mut self, time_sec: f32) -> bool {
        if !time_sec.is_finite() {
            return false;
        }
        const MIN_HALF: f32 = 0.15;
        let Some(idx) = self.segments.iter().position(|seg| {
            time_sec - seg.start_sec >= MIN_HALF && seg.end_sec - time_sec >= MIN_HALF
        }) else {
            return false;
        };
        let orig = self.segments[idx].clone();
        self.segments[idx] = ClipSegment {
            start_sec: orig.start_sec,
            end_sec: time_sec,
            speed: orig.speed,
            enabled: orig.enabled,
        };
        self.segments.insert(
            idx + 1,
            ClipSegment {
                start_sec: time_sec,
                end_sec: orig.end_sec,
                speed: orig.speed,
                enabled: orig.enabled,
            },
        );
        true
    }

    /// Toggles Cut/Keep on segment `idx` while guaranteeing at least 1 enabled segment remains.
    pub fn toggle_segment_enabled(&mut self, idx: usize) -> bool {
        if idx >= self.segments.len() {
            return false;
        }
        if self.segments[idx].enabled {
            let enabled_count = self.segments.iter().filter(|s| s.enabled).count();
            if enabled_count <= 1 {
                return false;
            }
            self.segments[idx].enabled = false;
        } else {
            self.segments[idx].enabled = true;
        }
        true
    }

    /// Removes segment `idx` if at least 1 other enabled segment remains; never leaves 0 kept segments.
    pub fn delete_segment(&mut self, idx: usize) -> bool {
        if idx >= self.segments.len() {
            return false;
        }
        let remaining_enabled = self
            .segments
            .iter()
            .enumerate()
            .filter(|&(i, s)| i != idx && s.enabled)
            .count();
        if remaining_enabled == 0 {
            return false;
        }
        self.segments.remove(idx);
        true
    }

    /// Sets segment `idx` playback speed, clamped to `0.25..=4.0`.
    pub fn set_segment_speed(&mut self, idx: usize, speed: f32) {
        if let Some(seg) = self.segments.get_mut(idx) {
            seg.speed = clamp_finite(speed, 0.25, 4.0, 1.0);
        }
    }

    /// Returns references to all enabled (kept) segments in order.
    pub fn kept_segments(&self) -> Vec<&ClipSegment> {
        self.segments.iter().filter(|s| s.enabled).collect()
    }

    /// Computes total output duration after cuts and speed adjustments.
    pub fn output_duration_sec(&self) -> f32 {
        self.segments
            .iter()
            .filter(|s| s.enabled)
            .map(|s| {
                let span = (s.end_sec - s.start_sec).max(0.0);
                let spd = clamp_finite(s.speed, 0.25, 4.0, 1.0);
                span / spd
            })
            .sum()
    }

    /// Returns `Some(current_source_sec)` if inside an enabled segment, jumps to the start of the
    /// next enabled segment after `current_source_sec`, or returns `None` if past all kept segments.
    pub fn next_kept_time(&self, current_source_sec: f32) -> Option<f32> {
        if !current_source_sec.is_finite() {
            return None;
        }
        if self.segments.iter().any(|s| {
            s.enabled
                && s.end_sec > s.start_sec
                && current_source_sec >= s.start_sec
                && current_source_sec < s.end_sec
        }) {
            return Some(current_source_sec);
        }
        self.segments
            .iter()
            .filter(|s| s.enabled && s.end_sec > s.start_sec && s.start_sec >= current_source_sec)
            .map(|s| s.start_sec)
            .min_by(|a, b| a.total_cmp(b))
    }

    /// Returns `true` when the project represents an unmodified full clip with default audio/video settings.
    pub fn is_identity(&self, total_dur: f32) -> bool {
        if !total_dur.is_finite() || total_dur <= 0.0 {
            return false;
        }
        if self.aspect_mode != ClipAspectMode::Original {
            return false;
        }
        if self.video_fade_in_sec.abs() >= 1e-3 || self.video_fade_out_sec.abs() >= 1e-3 {
            return false;
        }
        if self.audio_mix.mute_game
            || self.audio_mix.mute_mic
            || (self.audio_mix.game_volume - 1.0).abs() >= 1e-3
            || (self.audio_mix.mic_volume - 1.0).abs() >= 1e-3
            || self.audio_mix.fade_in_sec.abs() >= 1e-3
            || self.audio_mix.fade_out_sec.abs() >= 1e-3
        {
            return false;
        }
        if self.segments.len() != 1 {
            return false;
        }
        let seg = &self.segments[0];
        seg.enabled
            && (seg.speed - 1.0).abs() < 1e-3
            && seg.start_sec.abs() < 0.05
            && (seg.end_sec - total_dur).abs() < 0.05
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct JimpeeConfig {
    pub channels: HashMap<ChannelId, ChannelMixState>,
    pub channel_dsp: HashMap<ChannelId, ChannelDspConfig>,
    pub mic_dsp: MicDspConfig,
    /// ChatMix balance: -1.0 (100% Game) .. 0.0 (50/50 Neutral) .. +1.0 (100% Chat)
    pub chatmix: f32,
    pub streamer_mode: StreamerModeConfig,
    /// Persistent per-app channel assignment keyed by lowercase process name (e.g. "discord.exe")
    pub app_routes: HashMap<String, ChannelId>,
    /// Endpoint JIMPEE itself pinned each app to (lowercase process name -> endpoint ID), so only
    /// JIMPEE's own per-app outputs are ever undone and choices made in Windows are kept.
    #[serde(default)]
    pub app_output_pins: HashMap<String, String>,
    pub custom_presets: Vec<EqPreset>,
    pub hotkeys: HotkeyConfig,
    #[serde(default)]
    pub soundboard: SoundboardConfig,
    #[serde(default)]
    pub clips: ClipsConfig,
    pub minimize_to_tray: bool,
    /// Automatically re-attach the Direct Mic APO to the current microphone at every Windows boot
    /// (only when the APO was previously installed). Shows one UAC prompt.
    #[serde(default = "default_true_bool")]
    pub auto_reattach_mic_apo: bool,
    /// Unix timestamp (secs) of the Windows boot during which the last auto re-attach ran.
    #[serde(default)]
    pub apo_last_auto_boot: u64,
    /// Whether the first-launch onboarding setup wizard has been completed (or skipped).
    #[serde(default)]
    pub setup_completed: bool,
}

fn default_true_bool() -> bool {
    true
}

impl Default for JimpeeConfig {
    fn default() -> Self {
        let mut channels = HashMap::new();
        for ch in ChannelId::ALL {
            let mut state = ChannelMixState::default();
            if ch == ChannelId::Master || ch == ChannelId::Mic {
                state.linked_output = false;
            }
            channels.insert(ch, state);
        }

        let mut channel_dsp = HashMap::new();
        for ch in ChannelId::PLAYBACK_CHANNELS {
            channel_dsp.insert(ch, ChannelDspConfig::default());
        }

        Self {
            channels,
            channel_dsp,
            mic_dsp: MicDspConfig::default(),
            chatmix: 0.0,
            streamer_mode: StreamerModeConfig::default(),
            app_routes: HashMap::new(),
            app_output_pins: HashMap::new(),
            custom_presets: Vec::new(),
            hotkeys: HotkeyConfig::default(),
            soundboard: SoundboardConfig::default(),
            clips: ClipsConfig::default(),
            minimize_to_tray: true,
            auto_reattach_mic_apo: true,
            apo_last_auto_boot: 0,
            setup_completed: false,
        }
    }
}

impl JimpeeConfig {
    /// Clamps and validates all numeric parameters, replaces non-finite floats with safe defaults,
    /// ensures all canonical `ChannelId` entries exist, and normalizes `app_routes` keys to lowercase.
    pub fn sanitize(&mut self) {
        // 1. Ensure all ChannelId entries exist in channels & channel_dsp
        for ch in ChannelId::ALL {
            self.channels.entry(ch).or_insert_with(|| {
                let mut state = ChannelMixState::default();
                if ch == ChannelId::Master || ch == ChannelId::Mic {
                    state.linked_output = false;
                }
                state
            });
        }
        for ch in ChannelId::PLAYBACK_CHANNELS {
            self.channel_dsp.entry(ch).or_default();
        }

        // 2. Sanitize mixer channel states
        for state in self.channels.values_mut() {
            state.volume = clamp_finite(state.volume, 0.0, 1.0, 1.0);
            state.stream_volume = clamp_finite(state.stream_volume, 0.0, 1.0, 1.0);
        }

        // 3. Sanitize playback DSP chains
        for dsp in self.channel_dsp.values_mut() {
            sanitize_eq_config(&mut dsp.eq);
            dsp.ai_noise_cancel.strength =
                clamp_finite(dsp.ai_noise_cancel.strength, 0.0, 1.0, 0.85);
            dsp.bass_boost.gain_db = clamp_finite(dsp.bass_boost.gain_db, 0.0, 12.0, 4.0);
            dsp.voice_clarity.amount = clamp_finite(dsp.voice_clarity.amount, 0.0, 1.0, 0.4);
            dsp.smart_volume.intensity = clamp_finite(dsp.smart_volume.intensity, 0.0, 1.0, 0.5);
            dsp.smart_volume.target_db =
                clamp_finite(dsp.smart_volume.target_db, -48.0, -3.0, -18.0);
            dsp.smart_volume.max_boost_db =
                clamp_finite(dsp.smart_volume.max_boost_db, 0.0, 18.0, 10.0);
            dsp.spatial_audio.immersion = clamp_finite(dsp.spatial_audio.immersion, 0.0, 1.0, 0.5);
            dsp.spatial_audio.distance = clamp_finite(dsp.spatial_audio.distance, 0.0, 1.0, 0.35);
        }

        // 4. Sanitize microphone DSP chain
        let m = &mut self.mic_dsp;
        m.ai_noise_cancel.strength = clamp_finite(m.ai_noise_cancel.strength, 0.0, 1.0, 0.80);
        m.noise_reduction.background_amount =
            clamp_finite(m.noise_reduction.background_amount, 0.0, 1.0, 0.0);
        m.noise_reduction.impact_amount =
            clamp_finite(m.noise_reduction.impact_amount, 0.0, 1.0, 0.0);
        m.noise_gate.threshold_db = clamp_finite(m.noise_gate.threshold_db, -100.0, 0.0, -42.0);
        m.noise_gate.hysteresis_db = clamp_finite(m.noise_gate.hysteresis_db.abs(), 0.0, 30.0, 5.0);
        m.noise_gate.attack_ms = clamp_finite(m.noise_gate.attack_ms, 0.1, 500.0, 4.0);
        m.noise_gate.hold_ms = clamp_finite(m.noise_gate.hold_ms, 0.0, 5000.0, 180.0);
        m.noise_gate.release_ms = clamp_finite(m.noise_gate.release_ms, 1.0, 5000.0, 160.0);
        sanitize_eq_config(&mut m.eq);
        m.de_esser.amount = clamp_finite(m.de_esser.amount, 0.0, 1.0, 0.45);
        m.de_esser.freq_hz = clamp_finite(m.de_esser.freq_hz, 3500.0, 10_000.0, 6200.0);
        m.compressor.threshold_db = clamp_finite(m.compressor.threshold_db, -80.0, 0.0, -20.0);
        m.compressor.ratio = clamp_finite(m.compressor.ratio, 1.0, 100.0, 3.5);
        m.compressor.knee_db = clamp_finite(m.compressor.knee_db, 0.0, 48.0, 6.0);
        m.compressor.attack_ms = clamp_finite(m.compressor.attack_ms, 0.1, 500.0, 8.0);
        m.compressor.release_ms = clamp_finite(m.compressor.release_ms, 1.0, 5000.0, 120.0);
        m.compressor.makeup_gain_db = clamp_finite(m.compressor.makeup_gain_db, -24.0, 36.0, 3.0);
        m.limiter.ceiling_db = clamp_finite(m.limiter.ceiling_db, -12.0, 0.0, -0.5);
        m.limiter.release_ms = clamp_finite(m.limiter.release_ms, 1.0, 2000.0, 50.0);
        m.sidetone_volume = clamp_finite(m.sidetone_volume, 0.0, 1.0, 0.35);

        // 5. Sanitize ChatMix, presets, soundboard, clips, and app_routes
        self.chatmix = clamp_finite(self.chatmix, -1.0, 1.0, 0.0);

        for preset in &mut self.custom_presets {
            sanitize_eq_config(&mut preset.eq);
        }

        self.soundboard.mic_volume = clamp_finite(self.soundboard.mic_volume, 0.0, 1.5, 0.85);
        self.soundboard.monitor_volume =
            clamp_finite(self.soundboard.monitor_volume, 0.0, 1.0, 0.70);
        for clip in &mut self.soundboard.clips {
            clip.volume = clamp_finite(clip.volume, 0.0, 2.0, 1.0);
        }

        self.clips.upgrade();
        self.clips.clean_not_games();
        if self.clips.buffer_seconds == 0 {
            self.clips.buffer_seconds = 60;
        } else {
            self.clips.buffer_seconds = self.clips.buffer_seconds.clamp(5, 600);
        }
        if self.clips.fps == 0 {
            self.clips.fps = 60;
        } else {
            self.clips.fps = self.clips.fps.clamp(15, 120);
        }
        self.clips.desktop_volume = clamp_finite(self.clips.desktop_volume, 0.0, 1.5, 1.0);
        self.clips.mic_volume = clamp_finite(self.clips.mic_volume, 0.0, 1.5, 1.0);
        let enc_pref = self.clips.encoder_preference.trim().to_ascii_lowercase();
        self.clips.encoder_preference = match enc_pref.as_str() {
            "nvenc" | "amf" | "qsv" | "cpu" => enc_pref,
            _ => "auto".to_string(),
        };
        let vcodec = self.clips.video_codec.trim().to_ascii_lowercase();
        self.clips.video_codec = match vcodec.as_str() {
            "h264" | "hevc" | "av1" => vcodec,
            _ => "h264".to_string(),
        };

        let mut normalized_routes = HashMap::with_capacity(self.app_routes.len());
        for (k, v) in self.app_routes.drain() {
            let lower = k.to_ascii_lowercase();
            if !lower.is_empty() {
                normalized_routes.insert(lower, v);
            }
        }
        self.app_routes = normalized_routes;
        self.app_output_pins
            .retain(|app, endpoint| !app.is_empty() && !endpoint.trim().is_empty());
    }

    /// Dedicates a virtual cable to `channel`, or hands it back to automatic detection (`None`).
    /// A cable serves a single channel, so any previous binding of `device_id` is removed.
    pub fn bind_virtual_endpoint(&mut self, device_id: &str, channel: Option<ChannelId>) {
        for state in self.channels.values_mut() {
            if state.virtual_endpoint_id.as_deref() == Some(device_id) {
                state.virtual_endpoint_id = None;
            }
        }
        if let Some(ch) = channel.filter(|ch| *ch != ChannelId::Master) {
            self.channels.entry(ch).or_default().virtual_endpoint_id = Some(device_id.to_string());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceFlow {
    Render,
    Capture,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub flow: DeviceFlow,
    pub is_default: bool,
    pub is_virtual: bool,
    /// Suggested JIMPEE channel if auto-detected as a virtual endpoint
    pub suggested_channel: Option<ChannelId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioSessionInfo {
    pub pid: u32,
    pub process_name: String,
    pub display_name: String,
    #[serde(default)]
    pub friendly_app: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub exe_path: String,
    pub device_id: String,
    pub assigned_channel: Option<ChannelId>,
    pub is_capture: bool,
    pub volume: f32,
    pub muted: bool,
    pub peak: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeterSnapshot {
    pub peaks: HashMap<ChannelId, f32>,
    pub mic_telemetry: MicTelemetry,
    /// 32 normalized waveform samples (-1.0..1.0) for live AI Noise Cancellation wave display
    pub mic_waveform: Vec<f32>,
    /// Live incoming Chat AI VAD speech probability & 32-sample waveform
    #[serde(default)]
    pub chat_vad_probability: f32,
    #[serde(default)]
    pub chat_waveform: Vec<f32>,
    #[serde(default)]
    pub mic_apo_active: bool,
    pub engine_running: bool,
    pub active_virtual_channels: Vec<ChannelId>,
}

impl Default for MeterSnapshot {
    fn default() -> Self {
        let mut peaks = HashMap::new();
        for ch in ChannelId::ALL {
            peaks.insert(ch, 0.0);
        }
        Self {
            peaks,
            mic_telemetry: MicTelemetry::default(),
            mic_waveform: vec![0.0; 32],
            chat_vad_probability: 0.0,
            chat_waveform: vec![0.0; 32],
            mic_apo_active: false,
            engine_running: false,
            active_virtual_channels: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MicApoStatus {
    pub installed: bool,
    pub attached_device_id: Option<String>,
    pub active_live: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverStatus {
    pub virtual_drivers_detected: bool,
    pub detected_driver_family: String,
    pub mapped_endpoints: HashMap<ChannelId, String>,
    pub missing_channels: Vec<ChannelId>,
    pub message: String,
}
