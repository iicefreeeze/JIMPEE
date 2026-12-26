pub mod chatmix;
pub mod config;
pub mod model;
pub mod presets;

pub use chatmix::{compute_chatmix_gains, effective_channel_gain};
pub use config::{
    config_dir, config_file_path, load_config, load_config_from_path, presets_dir,
    sanitize_preset_filename, save_config, save_config_to_path, save_preset_file,
    save_preset_to_dir,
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
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn make_temp_test_dir(tag: &str) -> std::path::PathBuf {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "jimpee_audio_core_test_{}_{}_{}",
            tag,
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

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
    fn chatmix_and_effective_gain_handle_nan_and_inf_safely() {
        assert_eq!(compute_chatmix_gains(f32::NAN), (1.0, 1.0));
        assert_eq!(compute_chatmix_gains(f32::INFINITY), (1.0, 1.0));
        assert_eq!(compute_chatmix_gains(f32::NEG_INFINITY), (1.0, 1.0));

        assert_eq!(
            effective_channel_gain(f32::NAN, false, 1.0, false, 1.0),
            0.0
        );
        assert_eq!(
            effective_channel_gain(1.0, false, f32::NAN, false, 1.0),
            0.0
        );
        assert_eq!(
            effective_channel_gain(1.0, false, 1.0, false, f32::INFINITY),
            0.0
        );
        assert_eq!(effective_channel_gain(5.0, false, 2.0, false, 3.0), 1.0);
        assert_eq!(effective_channel_gain(-2.0, false, 0.5, false, 1.0), 0.0);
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

    #[test]
    fn legacy_partial_json_config_deserializes_and_sanitizes() {
        // Empty JSON object must deserialize cleanly using #[serde(default)]
        let mut empty: JimpeeConfig = serde_json::from_str("{}").unwrap();
        empty.sanitize();
        assert_eq!(empty.channels.len(), 6);
        assert_eq!(empty.channel_dsp.len(), 4);

        // Partial legacy JSON missing newer fields & missing channels
        let legacy = r#"{
            "channels": {
                "game": { "volume": 5.0, "muted": false }
            },
            "mic_dsp": {
                "high_pass_enabled": false,
                "compressor": { "enabled": true, "ratio": -2.0, "makeup_gain_db": 1000.0 }
            },
            "chatmix": 1e40,
            "clips": { "fps": 0, "buffer_seconds": 0 },
            "app_routes": { "Discord.EXE": "chat" }
        }"#;
        let mut cfg: JimpeeConfig = serde_json::from_str(legacy).unwrap();
        cfg.sanitize();

        assert_eq!(cfg.channels.len(), 6);
        assert_eq!(cfg.channel_dsp.len(), 4);
        assert_eq!(cfg.channels[&ChannelId::Game].volume, 1.0);
        assert!(!cfg.mic_dsp.high_pass_enabled);
        assert_eq!(cfg.mic_dsp.compressor.ratio, 1.0);
        assert_eq!(cfg.mic_dsp.compressor.makeup_gain_db, 36.0);
        // 1e40 deserializes to f32::INFINITY -> sanitized back to neutral 0.0
        assert_eq!(cfg.chatmix, 0.0);
        assert_eq!(cfg.clips.fps, 60);
        assert_eq!(cfg.clips.buffer_seconds, 30);
        assert_eq!(cfg.app_routes.get("discord.exe"), Some(&ChannelId::Chat));
        assert!(!cfg.app_routes.contains_key("Discord.EXE"));
    }

    #[test]
    fn config_atomic_save_backup_and_corrupt_quarantine() {
        let dir = make_temp_test_dir("atomic");
        let cfg_path = dir.join("config.json");

        // Save v1
        let v1 = JimpeeConfig {
            chatmix: -0.4,
            ..Default::default()
        };
        save_config_to_path(&cfg_path, &v1).unwrap();
        let loaded_v1 = load_config_from_path(&cfg_path);
        assert!((loaded_v1.chatmix - (-0.4)).abs() < 1e-5);

        // Save v2 -> rotates v1 into config.json.bak
        let v2 = JimpeeConfig {
            chatmix: 0.6,
            ..Default::default()
        };
        save_config_to_path(&cfg_path, &v2).unwrap();
        let loaded_v2 = load_config_from_path(&cfg_path);
        assert!((loaded_v2.chatmix - 0.6).abs() < 1e-5);
        assert!(dir.join("config.json.bak").exists());

        // Corrupt primary config.json -> must quarantine corrupt file & recover v1 from .bak!
        fs::write(&cfg_path, "{ truncated invalid json").unwrap();
        let recovered = load_config_from_path(&cfg_path);
        assert!(
            (recovered.chatmix - (-0.4)).abs() < 1e-5,
            "Expected recovery from .bak (chatmix=-0.4), got {}",
            recovered.chatmix
        );

        let quarantined = fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("config.json.corrupt.")
        });
        assert!(quarantined, "Corrupt config.json was not quarantined!");

        // Corrupt BOTH primary and backup -> falls back to default cleanly
        fs::write(dir.join("config.json.bak"), "not json").unwrap();
        let fallback = load_config_from_path(&cfg_path);
        assert_eq!(fallback.chatmix, 0.0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_concurrent_saves_never_corrupt() {
        let dir = make_temp_test_dir("concurrent");
        let cfg_path = dir.join("config.json");

        let mut handles = Vec::new();
        for t in 0..8u32 {
            let p = cfg_path.clone();
            handles.push(thread::spawn(move || {
                for i in 0..10u32 {
                    let cfg = JimpeeConfig {
                        chatmix: ((t * 10 + i) as f32 / 80.0) * 2.0 - 1.0,
                        ..Default::default()
                    };
                    save_config_to_path(&p, &cfg).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let raw = fs::read_to_string(&cfg_path).unwrap();
        let parsed: JimpeeConfig = serde_json::from_str(&raw).unwrap();
        assert!(parsed.chatmix.is_finite() && (-1.0..=1.0).contains(&parsed.chatmix));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preset_filename_sanitization_and_atomic_save() {
        assert_eq!(sanitize_preset_filename(""), "preset");
        assert_eq!(sanitize_preset_filename("   "), "preset");
        assert_eq!(sanitize_preset_filename("..."), "preset");
        assert_eq!(sanitize_preset_filename("aux"), "preset_aux");
        assert_eq!(sanitize_preset_filename("AUX"), "preset_AUX");
        assert_eq!(sanitize_preset_filename("CON"), "preset_CON");
        assert_eq!(sanitize_preset_filename("nul"), "preset_nul");
        assert_eq!(sanitize_preset_filename("COM1"), "preset_COM1");
        assert_eq!(sanitize_preset_filename("LPT9"), "preset_LPT9");

        let long_id = "a".repeat(200);
        assert_eq!(sanitize_preset_filename(&long_id).len(), 64);

        let dir = make_temp_test_dir("presets");
        let preset = EqPreset {
            id: "aux".into(),
            name: "Aux Custom".into(),
            category: "aux".into(),
            built_in: false,
            eq: audio_dsp::ParametricEqConfig::default(),
        };
        let saved_path = save_preset_to_dir(&dir, &preset).unwrap();
        assert_eq!(
            saved_path.file_name().unwrap().to_string_lossy(),
            "preset_aux.json"
        );
        let raw = fs::read_to_string(&saved_path).unwrap();
        let back: EqPreset = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.id, "aux");
        assert_eq!(back.name, "Aux Custom");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clips_encoder_preference_sanitizes_and_defaults() {
        // Legacy ClipsConfig JSON without encoder_preference defaults to "auto"
        let legacy: ClipsConfig = serde_json::from_str(r#"{"fps": 60}"#).unwrap();
        assert_eq!(legacy.encoder_preference, "auto");

        let mut cfg = JimpeeConfig::default();
        cfg.clips.encoder_preference = " AMF ".into();
        cfg.sanitize();
        assert_eq!(cfg.clips.encoder_preference, "amf");

        cfg.clips.encoder_preference = "nvenc".into();
        cfg.sanitize();
        assert_eq!(cfg.clips.encoder_preference, "nvenc");

        cfg.clips.encoder_preference = "bogus_encoder".into();
        cfg.sanitize();
        assert_eq!(cfg.clips.encoder_preference, "auto");
    }
}
