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
    AudioDeviceInfo, AudioSessionInfo, ChannelId, ChannelMixState, ClipAspectMode, ClipAudioMix,
    ClipBookmark, ClipNleProject, ClipSegment, ClipsConfig, DeviceFlow, DriverStatus, EqPreset,
    HotkeyConfig, JimpeeConfig, MeterSnapshot, MicApoStatus, ReplayMode, ReplayStorage, SoundClip,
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
        assert!(!empty.setup_completed);

        let done_cfg = JimpeeConfig {
            setup_completed: true,
            ..Default::default()
        };
        let done_json = serde_json::to_string(&done_cfg).unwrap();
        let done_back: JimpeeConfig = serde_json::from_str(&done_json).unwrap();
        assert!(done_back.setup_completed);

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
            "app_routes": { "Discord.EXE": "chat" },
            "app_output_pins": { "discord.exe": "cable", "stale.exe": " " }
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
        assert_eq!(cfg.clips.buffer_seconds, 60);
        assert_eq!(cfg.app_routes.get("discord.exe"), Some(&ChannelId::Chat));
        assert!(!cfg.app_routes.contains_key("Discord.EXE"));
        assert_eq!(cfg.app_output_pins.len(), 1);
        assert_eq!(cfg.app_output_pins["discord.exe"], "cable");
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

    #[test]
    fn old_clip_settings_move_to_one_minute_and_keep_the_shortcut() {
        let load = |clips: &str| {
            let mut cfg: JimpeeConfig =
                serde_json::from_str(&format!(r#"{{"clips": {clips}}}"#)).unwrap();
            cfg.sanitize();
            cfg
        };
        let old = load(
            r#"{"enabled": true, "buffer_seconds": 30, "save_hotkey": "Alt+F10", "only_record_in_game": false}"#,
        );
        assert!(old.clips.enabled);
        assert_eq!(old.clips.buffer_seconds, 60);
        assert_eq!(old.clips.save_hotkey, "Alt+F10");
        assert_eq!(old.clips.replay_mode, ReplayMode::WhileGameOpen);
        assert_eq!(old.clips.replay_storage, ReplayStorage::Memory);

        // Any other length was a choice
        for secs in [15, 120] {
            let kept = load(&format!(r#"{{"buffer_seconds": {secs}}}"#));
            assert_eq!(kept.clips.buffer_seconds, secs);
        }

        // 30 s picked after the move is a choice too
        let mut chosen = old;
        chosen.clips.buffer_seconds = 30;
        let mut again: JimpeeConfig =
            serde_json::from_str(&serde_json::to_string(&chosen).unwrap()).unwrap();
        again.sanitize();
        assert_eq!(again.clips.buffer_seconds, 30);

        let fresh = ClipsConfig::default();
        assert_eq!(fresh.buffer_seconds, 60);
        assert_eq!(fresh.save_hotkey, "Ctrl+G");
    }

    #[test]
    fn apps_marked_as_not_a_game_are_remembered_once_whatever_the_case() {
        let mut cfg = JimpeeConfig::default();
        cfg.clips.mark_not_game(" Foo.EXE ");
        cfg.clips.mark_not_game("foo.exe");
        cfg.clips.mark_not_game("  ");
        assert_eq!(cfg.clips.not_games, vec!["foo.exe".to_string()]);
        assert!(cfg.clips.is_not_game("FOO.exe"));
        assert!(!cfg.clips.is_not_game("bar.exe"));

        // Hand-edited settings file
        cfg.clips.not_games = vec![" Player.EXE".into(), "player.exe".into(), "".into()];
        cfg.sanitize();
        assert_eq!(cfg.clips.not_games, vec!["player.exe".to_string()]);
    }

    #[test]
    fn clips_config_new_fields_defaults_backwards_compat_and_codec_sanitize() {
        // Legacy ClipsConfig JSON missing all new fields must deserialize with proper defaults
        let legacy: ClipsConfig = serde_json::from_str(r#"{"fps": 30}"#).unwrap();
        assert_eq!(legacy.fps, 30);
        assert_eq!(legacy.video_codec, "h264");
        assert!(legacy.separate_audio_tracks);
        assert!(legacy.auto_detect_game);
        assert_eq!(legacy.replay_mode, ReplayMode::WhileGameOpen);
        assert_eq!(legacy.replay_storage, ReplayStorage::Memory);
        assert!(legacy.show_save_overlay);
        assert_eq!(legacy.bookmark_hotkey, "Ctrl+Alt+F9");

        let mut cfg = JimpeeConfig::default();
        cfg.clips.video_codec = " HEVC ".into();
        cfg.sanitize();
        assert_eq!(cfg.clips.video_codec, "hevc");

        cfg.clips.video_codec = "AV1".into();
        cfg.sanitize();
        assert_eq!(cfg.clips.video_codec, "av1");

        cfg.clips.video_codec = "vp9".into();
        cfg.sanitize();
        assert_eq!(cfg.clips.video_codec, "h264");
    }

    #[test]
    fn clip_nle_project_split_toggle_delete_duration_and_navigation() {
        let mut proj = ClipNleProject::new_full(20.0);
        assert!(proj.is_identity(20.0));
        assert_eq!(proj.kept_segments().len(), 1);
        assert!((proj.output_duration_sec() - 20.0).abs() < 1e-4);

        // Cannot disable or delete the sole enabled segment
        assert!(!proj.toggle_segment_enabled(0));
        assert!(!proj.delete_segment(0));

        // Split too close to boundary (< 0.15s) fails
        assert!(!proj.split_at(0.10));
        assert!(!proj.split_at(19.90));
        assert!(!proj.split_at(f32::NAN));

        // Valid splits at 5.0 and 12.0 -> [0..5], [5..12], [12..20]
        assert!(proj.split_at(5.0));
        assert!(proj.split_at(12.0));
        assert_eq!(proj.segments.len(), 3);
        assert!(!proj.is_identity(20.0));

        // Cut middle segment [5..12]
        assert!(proj.toggle_segment_enabled(1));
        assert!(!proj.segments[1].enabled);
        assert_eq!(proj.kept_segments().len(), 2);
        assert!((proj.output_duration_sec() - 13.0).abs() < 1e-4);

        // Speed up third segment [12..20] to 2.0x -> 8.0 / 2.0 = 4.0s -> total 9.0s
        proj.set_segment_speed(2, 2.0);
        assert!((proj.output_duration_sec() - 9.0).abs() < 1e-4);
        // Clamps extreme speeds
        proj.set_segment_speed(2, 100.0);
        assert_eq!(proj.segments[2].speed, 4.0);
        proj.set_segment_speed(2, 0.01);
        assert_eq!(proj.segments[2].speed, 0.25);
        proj.set_segment_speed(2, 2.0);

        // next_kept_time skips cut segment [5..12] and handles boundaries cleanly
        assert_eq!(proj.next_kept_time(-1.0), Some(0.0));
        assert_eq!(proj.next_kept_time(0.0), Some(0.0));
        assert_eq!(proj.next_kept_time(2.5), Some(2.5));
        assert_eq!(proj.next_kept_time(5.0), Some(12.0));
        assert_eq!(proj.next_kept_time(8.5), Some(12.0));
        assert_eq!(proj.next_kept_time(12.0), Some(12.0));
        assert_eq!(proj.next_kept_time(19.9), Some(19.9));
        assert_eq!(proj.next_kept_time(20.0), None);
        assert_eq!(proj.next_kept_time(25.0), None);
        assert_eq!(proj.next_kept_time(f32::NAN), None);

        // Delete disabled middle segment succeeds; remaining kept segments still 2
        assert!(proj.delete_segment(1));
        assert_eq!(proj.segments.len(), 2);
        assert_eq!(proj.kept_segments().len(), 2);

        // Delete first enabled segment succeeds (1 enabled segment remains)
        assert!(proj.delete_segment(0));
        assert_eq!(proj.segments.len(), 1);

        // Cannot delete or disable the final remaining enabled segment
        assert!(!proj.delete_segment(0));
        assert!(!proj.toggle_segment_enabled(0));
    }

    #[test]
    fn clip_nle_project_sanitize_and_json_roundtrip() {
        let mut proj = ClipNleProject {
            segments: vec![
                ClipSegment {
                    start_sec: -5.0,
                    end_sec: 0.02, // too short (< 0.05s) -> pruned
                    speed: 10.0,
                    enabled: true,
                },
                ClipSegment {
                    start_sec: 4.0,
                    end_sec: 50.0, // clamped to 10.0
                    speed: 0.1,    // clamped to 0.25
                    enabled: false,
                },
                ClipSegment {
                    start_sec: 1.0,
                    end_sec: 3.0,
                    speed: f32::NAN, // default 1.0
                    enabled: false,
                },
            ],
            audio_mix: ClipAudioMix {
                game_volume: 5.0,
                mic_volume: -1.0,
                mute_game: false,
                mute_mic: true,
                fade_in_sec: 12.0,
                fade_out_sec: f32::NAN,
            },
            aspect_mode: ClipAspectMode::Vertical9x16Crop,
            crop_x_offset: 3.5,
            video_fade_in_sec: -2.0,
            video_fade_out_sec: 9.0,
            bookmarks: vec![
                ClipBookmark {
                    time_sec: 15.0,
                    label: "Late".into(),
                },
                ClipBookmark {
                    time_sec: 2.0,
                    label: "Early".into(),
                },
            ],
        };

        proj.sanitize(10.0);

        // Sorted & pruned segments, with first auto-re-enabled since none were enabled
        assert_eq!(proj.segments.len(), 2);
        assert_eq!(proj.segments[0].start_sec, 1.0);
        assert_eq!(proj.segments[0].end_sec, 3.0);
        assert_eq!(proj.segments[0].speed, 1.0);
        assert!(proj.segments[0].enabled);
        assert_eq!(proj.segments[1].start_sec, 4.0);
        assert_eq!(proj.segments[1].end_sec, 10.0);
        assert_eq!(proj.segments[1].speed, 0.25);

        assert_eq!(proj.audio_mix.game_volume, 2.0);
        assert_eq!(proj.audio_mix.mic_volume, 0.0);
        assert_eq!(proj.audio_mix.fade_in_sec, 5.0);
        assert_eq!(proj.audio_mix.fade_out_sec, 0.0);
        assert_eq!(proj.crop_x_offset, 1.0);
        assert_eq!(proj.video_fade_in_sec, 0.0);
        assert_eq!(proj.video_fade_out_sec, 5.0);

        // Bookmarks clamped and sorted chronologically
        assert_eq!(proj.bookmarks.len(), 2);
        assert_eq!(proj.bookmarks[0].time_sec, 2.0);
        assert_eq!(proj.bookmarks[0].label, "Early");
        assert_eq!(proj.bookmarks[1].time_sec, 10.0);
        assert_eq!(proj.bookmarks[1].label, "Late");

        // JSON roundtrip & partial JSON defaults
        let json = serde_json::to_string(&proj).unwrap();
        let back: ClipNleProject = serde_json::from_str(&json).unwrap();
        assert_eq!(back, proj);

        let mut empty: ClipNleProject = serde_json::from_str("{}").unwrap();
        empty.sanitize(15.0);
        assert!(empty.is_identity(15.0));
    }
}
