use audio_dsp::{ChannelDspConfig, MicDspConfig, MicTelemetry, ParametricEqConfig};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamerModeConfig {
    pub enabled: bool,
    pub personal_device_id: Option<String>,
    pub stream_device_id: Option<String>,
}

impl Default for StreamerModeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            personal_device_id: None,
            stream_device_id: None,
        }
    }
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct EqPreset {
    pub id: String,
    pub name: String,
    pub category: String,
    pub built_in: bool,
    pub eq: ParametricEqConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SoundClip {
    pub id: String,
    pub name: String,
    pub path: String,
    pub volume: f32,
    pub hotkey: String,
    pub color_index: u8,
}

impl Default for SoundClip {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            path: String::new(),
            volume: 1.0,
            hotkey: String::new(),
            color_index: 0,
        }
    }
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
    pub normalize_volume: bool,
    pub stop_hotkey: String,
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
    pub soundboard: SoundboardConfig,
    pub clips: ClipsConfig,
    pub minimize_to_tray: bool,
    /// Choice made with the "Start with Windows" switch. None = never decided on this PC.
    pub start_with_windows: Option<bool>,
    /// Automatically re-attach the Direct Mic APO to the current microphone at every Windows boot
    /// (only when the APO was previously installed). Shows one UAC prompt.
    pub auto_reattach_mic_apo: bool,
    /// Unix timestamp (secs) of the Windows boot during which the last auto re-attach ran.
    pub apo_last_auto_boot: u64,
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
            start_with_windows: None,
            auto_reattach_mic_apo: true,
            apo_last_auto_boot: 0,
        }
    }
}

impl JimpeeConfig {
    /// Adds back any channel absent from a loaded settings file.
    pub fn restore_missing_channels(&mut self) {
        let defaults = Self::default();
        for (ch, state) in defaults.channels {
            self.channels.entry(ch).or_insert(state);
        }
        for (ch, dsp) in defaults.channel_dsp {
            self.channel_dsp.entry(ch).or_insert(dsp);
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
