use audio_dsp::{
    ChannelDspConfig, MicDspConfig, MicTelemetry, ParametricEqConfig, DEFAULT_BAND_FREQS,
    EQ_BAND_COUNT,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipsConfig {
    /// Whether the Instant Replay buffer auto-starts with JIMPEE
    pub enabled: bool,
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
    /// Global hotkey to save the instant replay buffer (default: "Alt+F10")
    pub save_hotkey: String,
    /// Output directory (empty = %USERPROFILE%\Videos\JIMPEE Clips)
    pub output_dir: String,
}

impl Default for ClipsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            buffer_seconds: 30,
            fps: 60,
            max_height: 1080,
            quality: "Balanced".to_string(),
            encoder_preference: default_encoder_preference(),
            capture_desktop_audio: true,
            capture_mic_audio: true,
            desktop_volume: 1.0,
            mic_volume: 1.0,
            save_sound: true,
            save_hotkey: "Alt+F10".to_string(),
            output_dir: String::new(),
        }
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
            custom_presets: Vec::new(),
            hotkeys: HotkeyConfig::default(),
            soundboard: SoundboardConfig::default(),
            clips: ClipsConfig::default(),
            minimize_to_tray: true,
            auto_reattach_mic_apo: true,
            apo_last_auto_boot: 0,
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

        if self.clips.buffer_seconds == 0 {
            self.clips.buffer_seconds = 30;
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

        let mut normalized_routes = HashMap::with_capacity(self.app_routes.len());
        for (k, v) in self.app_routes.drain() {
            let lower = k.to_ascii_lowercase();
            if !lower.is_empty() {
                normalized_routes.insert(lower, v);
            }
        }
        self.app_routes = normalized_routes;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceFlow {
    Render,
    Capture,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
