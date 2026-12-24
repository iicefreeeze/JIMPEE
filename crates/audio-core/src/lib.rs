pub mod chatmix;
pub mod config;
pub mod model;
pub mod presets;

pub use chatmix::{compute_chatmix_gains, effective_channel_gain};
pub use config::{
    config_dir, config_file_path, load_config, load_config_from, load_config_report, presets_dir,
    resolve_autostart, save_config, save_config_to, save_preset_file, LoadedConfig,
};
pub use model::{
    AudioDeviceInfo, AudioSessionInfo, ChannelId, ChannelMixState, ClipsConfig, DeviceFlow,
    DriverStatus, EqPreset, HotkeyConfig, JimpeeConfig, MeterSnapshot, MicApoStatus, SoundClip,
    SoundboardConfig, StreamerModeConfig,
};
pub use presets::built_in_presets;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chatmix_curve_behaves_correctly() {
        assert_eq!(compute_chatmix_gains(0.0), (1.0, 1.0));
        assert_eq!(compute_chatmix_gains(-1.0), (1.0, 0.0));
        assert_eq!(compute_chatmix_gains(1.0), (0.0, 1.0));

        let (g, c) = compute_chatmix_gains(-0.5);
        assert_eq!(g, 1.0);
        assert!(c > 0.2 && c < 0.4);
    }

    #[test]
    fn default_config_roundtrips_json() {
        let cfg = JimpeeConfig::default();
        let json = serde_json::to_string(&cfg).unwrap();
        let back: JimpeeConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.channels.len(), 6);
        assert_eq!(back.chatmix, 0.0);
    }

    #[test]
    fn built_in_presets_are_valid_and_unique() {
        let presets = built_in_presets();
        assert!(presets.len() >= 8);
        let mut ids = std::collections::HashSet::new();
        for p in &presets {
            assert!(ids.insert(p.id.clone()), "Duplicate preset id: {}", p.id);
            assert!(!p.name.is_empty());
            assert_eq!(p.eq.bands.len(), 10);
            for b in &p.eq.bands {
                assert!(b.freq_hz >= 20.0 && b.freq_hz <= 20_000.0);
                assert!(b.gain_db.is_finite() && b.gain_db.abs() <= 24.0);
                assert!(b.q > 0.0 && b.q.is_finite());
            }
        }
    }

    #[test]
    fn effective_channel_gain_respects_mutes_and_chatmix() {
        assert_eq!(effective_channel_gain(1.0, true, 1.0, false, 1.0), 0.0);
        assert_eq!(effective_channel_gain(1.0, false, 1.0, true, 1.0), 0.0);
        let g = effective_channel_gain(0.8, false, 0.5, false, 0.5);
        assert!((g - 0.2).abs() < 1e-5);
    }
}
