pub mod clips;
pub mod clips_buffer;
pub mod clips_game_watch;
pub mod clips_nle;
pub mod clips_overlay;
pub mod clips_screen;
pub mod com;
pub mod devices;
pub mod diagnostics;
pub mod driver_setup;
pub mod engine;
pub mod file_drag;
pub mod hotkeys;
pub mod policy;
pub mod routing;
pub mod sessions;
pub mod shortcut_recorder;
pub mod soundboard;
pub mod studio;
pub mod updater;
pub mod window_ops;

pub use clips::{
    clips_output_dir, compress_clip_for_discord, delete_clip_file, detect_gpu_encoder,
    detect_gpu_encoder_for_preference, export_clip_for_discord_tier, extract_preview_frame_rgb,
    list_saved_clips, load_clip_for_editor, open_clip_in_player, play_clip_saved_chime,
    replay_estimate, reveal_clip_in_explorer, CapturePipelineMode, ClipEditorMedia, ClipRecorder,
    ClipVideoPlayer, ClipsRuntimeState, DiscordTier, GpuEncoderInfo, ReplayEstimate, RgbFrame,
    SavedClipInfo,
};
pub use clips_nle::{
    export_nle_clip, load_clip_sidecar, probe_clip_tracks, render_nle_preview_audio,
    save_clip_sidecar, ClipSidecarMeta, ClipTrackInfo,
};
pub use clips_overlay::{show_clip_toast, ActiveGameInfo};
pub use devices::{
    auto_map_virtual_endpoints, classify_virtual_device, default_physical_capture_device,
    default_physical_render_device, list_audio_devices,
};
pub use diagnostics::{
    build_github_issue_url, collect_diagnostics, format_bug_report_markdown,
    format_diagnostics_section_markdown, format_github_issue_markdown,
    is_bug_report_relay_configured, redact_usernames, resolve_bug_report_endpoint,
    submit_bug_report, submit_bug_report_default, BugReportPayload, BugReportSubmitResult,
    DiagnosticSnapshot, DEFAULT_BUG_REPORT_ENDPOINT,
};
pub use driver_setup::{
    check_driver_status, check_mic_apo_status, driver_status_from, install_mic_apo,
    install_virtual_drivers, uninstall_mic_apo, windows_boot_unix_secs,
};
pub use engine::{AudioEngine, DeviceChangeCounter};
pub use file_drag::{copy_file_to_clipboard, start_native_file_drag};
pub use hotkeys::{hotkey_name, parse_hotkey, ClipHotkeyGate, GlobalHotkeyManager, HotkeyAction};
pub use policy::{
    clear_process_audio_endpoint, set_default_audio_endpoint, set_process_audio_endpoint,
};
pub use routing::{
    apps_on_cables, release_endpoint, resolve_virtual_endpoints, AppRouteAction, AppRouter,
    EndpointTarget, EnginePlan, CABLE_CHANNELS,
};
pub use sessions::{
    list_audio_sessions, sync_new_session_volumes, sync_session_volumes, KnownSessions,
};
pub use shortcut_recorder::{record_key, RecordedShortcut, RefusedKey, ShortcutRecorder};
pub use soundboard::{
    decode_audio_to_48k_mono, normalize_clip_loudness, pick_sound_files, SoundboardPlayer,
    SoundboardRuntimeState,
};
pub use studio::{
    check_studio_tools, compute_waveform_peaks, download_youtube_media, export_clip_for_soundboard,
    export_clip_mp3, export_trimmed_video, install_studio_tools, load_local_media,
    pick_cookies_txt_file, pick_studio_media_file, render_edited_audio, saved_cookies_txt_path,
    write_wav_16bit, LoadedStudioMedia, StudioEditParams, StudioLoopbackRecorder,
    StudioPreviewPlayer, StudioPreviewState, StudioRecordState, StudioToolsStatus,
};
pub use updater::{
    check_for_updates, download_and_apply_update, is_newer_version, is_start_with_windows_enabled,
    open_url_in_browser, parse_github_release_json, parse_sha256_for_asset, set_start_with_windows,
    UpdateCheckResult, UpdateInfo, CURRENT_VERSION, GITHUB_REPO,
};
pub use window_ops::{
    find_process_main_hwnd, is_window_visible, post_close_window, restore_and_focus_window,
    SingleInstanceGuard, SingleInstanceStatus,
};

#[cfg(test)]
mod unit_tests {
    use super::*;
    use audio_core::{AudioDeviceInfo, ChannelId, DeviceFlow};
    use std::fs;

    /// Builds a minimal synthetic uncompressed ZIP file in memory for testing zip-slip/symlink rejection.
    fn build_minimal_zip(entries: &[(&str, &[u8], u16, u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();

        for &(name, data, ver_made_by, ext_attr) in entries {
            let local_offset = out.len() as u32;
            let name_bytes = name.as_bytes();
            let name_len = name_bytes.len() as u16;
            let data_len = data.len() as u32;

            // Local file header (PK\x03\x04)
            out.extend_from_slice(&[0x50, 0x4B, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // stored
            out.extend_from_slice(&0u16.to_le_bytes()); // time
            out.extend_from_slice(&0u16.to_le_bytes()); // date
            out.extend_from_slice(&0u32.to_le_bytes()); // crc
            out.extend_from_slice(&data_len.to_le_bytes());
            out.extend_from_slice(&data_len.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            // Central directory header (PK\x01\x02)
            cd.extend_from_slice(&[0x50, 0x4B, 0x01, 0x02]);
            cd.extend_from_slice(&ver_made_by.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&data_len.to_le_bytes());
            cd.extend_from_slice(&data_len.to_le_bytes());
            cd.extend_from_slice(&name_len.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&ext_attr.to_le_bytes());
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        let count = entries.len() as u16;
        out.extend_from_slice(&cd);

        // End of central directory (PK\x05\x06)
        out.extend_from_slice(&[0x50, 0x4B, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn updater_semver_json_and_strict_checksum_matching() {
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.9.0", "0.10.0"));
        assert!(is_newer_version("0.1.0", "1.0.0"));
        assert!(!is_newer_version("0.2.0", "v0.2.0"));
        assert!(!is_newer_version("0.3.0", "v0.2.9"));

        let sample_json = r#"{
            "tag_name": "v0.2.0",
            "name": "JIMPEE v0.2.0",
            "body": "- Added Clip Studio\n- Added Soundboard Post-AI-NC",
            "html_url": "https://github.com/iicefreeeze/JIMPEE/releases/tag/v0.2.0",
            "assets": [
                {
                    "name": "JIMPEE-windows-x64.zip",
                    "browser_download_url": "https://github.com/iicefreeeze/JIMPEE/releases/download/v0.2.0/JIMPEE-windows-x64.zip"
                },
                {
                    "name": "checksums.sha256",
                    "browser_download_url": "https://github.com/iicefreeeze/JIMPEE/releases/download/v0.2.0/checksums.sha256"
                }
            ]
        }"#;
        let info = parse_github_release_json(sample_json, "0.1.0").expect("parse release json");
        assert!(info.is_newer);
        assert_eq!(info.latest_version, "0.2.0");
        assert_eq!(info.asset_name, "JIMPEE-windows-x64.zip");
        assert!(info.sha256_url.is_some());

        let h = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        // Exact match and leading `*` / `./` accepted
        assert_eq!(
            parse_sha256_for_asset(
                &format!("{h}  JIMPEE-windows-x64.zip\n"),
                "JIMPEE-windows-x64.zip"
            )
            .as_deref(),
            Some(h)
        );
        assert_eq!(
            parse_sha256_for_asset(
                &format!("{h} *./JIMPEE-windows-x64.zip\n"),
                "JIMPEE-windows-x64.zip"
            )
            .as_deref(),
            Some(h)
        );
        // Reject loose ends_with spoofing and hash-only fallback lines
        assert!(parse_sha256_for_asset(
            &format!("{h}  evil-JIMPEE-windows-x64.zip\n"),
            "JIMPEE-windows-x64.zip"
        )
        .is_none());
        assert!(parse_sha256_for_asset(&format!("{h}\n"), "JIMPEE-windows-x64.zip").is_none());
    }

    #[test]
    fn updater_sha256_matches_nist_fips_180_4_vectors() {
        assert_eq!(
            updater::sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            updater::sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            updater::sha256_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn updater_rejects_traversal_untrusted_hosts_fail_open_and_unsafe_urls() {
        // Asset name validation
        assert!(updater::is_safe_asset_name("JIMPEE-windows-x64.zip"));
        assert!(!updater::is_safe_asset_name("..\\evil.zip"));
        assert!(!updater::is_safe_asset_name("../evil.zip"));
        assert!(!updater::is_safe_asset_name("C:\\evil.zip"));
        assert!(!updater::is_safe_asset_name(".hidden.zip"));
        assert!(!updater::is_safe_asset_name("evil\u{2019});calc;#.zip"));

        // GitHub host allowlist
        assert!(updater::is_allowed_github_url(
            "https://github.com/iicefreeeze/JIMPEE/releases/download/v1.0.0/JIMPEE.zip"
        ));
        assert!(updater::is_allowed_github_url(
            "https://objects.githubusercontent.com/github-production-release-asset/123"
        ));
        assert!(!updater::is_allowed_github_url(
            "http://github.com/iicefreeeze/JIMPEE/releases/download/v1.0.0/JIMPEE.zip"
        ));
        assert!(!updater::is_allowed_github_url(
            "https://evil.example.com/github.com/JIMPEE.zip"
        ));
        assert!(!updater::is_allowed_github_url(
            "https://github.com@evil.example.com/JIMPEE.zip"
        ));

        // Browser URL validation
        assert!(updater::is_safe_browser_url(
            "https://github.com/iicefreeeze/JIMPEE/issues/new"
        ));
        assert!(updater::is_safe_browser_url("http://127.0.0.1:8080/test"));
        assert!(!updater::is_safe_browser_url(
            "file:///C:/Windows/System32/calc.exe"
        ));
        assert!(!updater::is_safe_browser_url(
            r"\\attacker\share\payload.exe"
        ));
        assert!(!updater::is_safe_browser_url("ms-msdt:/id PCWDiagnostic"));
        assert!(!updater::is_safe_browser_url("https://github.com/foo bar"));
        assert!(!updater::is_safe_browser_url("https://github.com/foo\nbar"));

        // Fail-closed: missing sha256_url MUST abort immediately without touching network
        let missing_sha = UpdateInfo {
            current_version: "0.1.0".into(),
            latest_version: "0.2.0".into(),
            release_name: "v0.2.0".into(),
            notes: String::new(),
            asset_name: "JIMPEE-windows-x64.zip".into(),
            zip_url: "https://github.com/iicefreeeze/JIMPEE/releases/download/v0.2.0/JIMPEE-windows-x64.zip".into(),
            sha256_url: None,
            html_url: "https://github.com/iicefreeeze/JIMPEE/releases".into(),
            is_newer: true,
        };
        let err = download_and_apply_update(&missing_sha, |_, _| {}).unwrap_err();
        assert!(
            err.contains("SHA-256"),
            "Expected fail-closed SHA-256 error, got: {err}"
        );

        // ZIP central directory validator: accepts clean archive, rejects zip-slip & Unix symlink
        let tmp = std::env::temp_dir().join(format!("jimpee_zip_sec_{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp);

        let clean_zip = tmp.join("clean.zip");
        fs::write(
            &clean_zip,
            build_minimal_zip(&[("jimpee.exe", b"MZ", 0, 0)]),
        )
        .unwrap();
        assert!(updater::validate_zip_archive(&clean_zip).is_ok());

        let slip_zip = tmp.join("slip.zip");
        fs::write(
            &slip_zip,
            build_minimal_zip(&[("../evil.exe", b"MZ", 0, 0)]),
        )
        .unwrap();
        assert!(updater::validate_zip_archive(&slip_zip).is_err());

        let symlink_zip = tmp.join("sym.zip");
        let unix_symlink_attr = (0o120777u32) << 16;
        fs::write(
            &symlink_zip,
            build_minimal_zip(&[("jimpee.exe", b"/etc/passwd", 3 << 8, unix_symlink_attr)]),
        )
        .unwrap();
        assert!(updater::validate_zip_archive(&symlink_zip).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sessions_known_helper_handles_unicode_windowsapps_without_panic() {
        // Turkish capital I-with-dot (U+0130, 2 UTF-8 bytes) lowercases to 3 UTF-8 bytes;
        // previously caused a UTF-8 byte-offset slicing panic.
        let tricky = "C:\\İ\\İ\\WindowsApps\\AppleInc.AppleMusicWin_1.2.3_x64\\Helper.exe";
        let res = sessions::known_helper_info("helper.exe", tricky);
        assert_eq!(
            res,
            Some((
                "AppleInc.AppleMusicWin".into(),
                "Windows Store app (AppleInc.AppleMusicWin)".into()
            ))
        );

        let known = sessions::known_helper_info("discord.exe", r"C:\Apps\Discord.exe");
        assert_eq!(known.as_ref().map(|x| x.0.as_str()), Some("Discord"));
    }

    #[test]
    fn file_drag_strips_extended_and_unc_prefixes_cleanly() {
        assert_eq!(
            file_drag::strip_extended_path_prefix(r"\\?\C:\Users\Alice\clip.mp4"),
            r"C:\Users\Alice\clip.mp4"
        );
        assert_eq!(
            file_drag::strip_extended_path_prefix(r"\\?\UNC\nas\clips\highlight.mp4"),
            r"\\nas\clips\highlight.mp4"
        );
        assert_eq!(
            file_drag::strip_extended_path_prefix(r"D:\Clips\test.mp4"),
            r"D:\Clips\test.mp4"
        );
    }

    #[test]
    fn diagnostics_redacts_case_insensitive_username_profile_and_hostname() {
        let sample = "Path C:\\Users\\johnd\\AppData, device JOHNDOE's AirPods, host DESKTOP-ALPHA, audio media disabled";
        let redacted = diagnostics::redact_pii_with(
            sample,
            Some("JohnDoe"),
            Some(r"C:\Users\johnd"),
            Some("desktop-alpha"),
        );
        assert!(!redacted.to_lowercase().contains("johndoe"));
        assert!(!redacted.to_lowercase().contains("johnd"));
        assert!(!redacted.to_lowercase().contains("desktop-alpha"));
        assert!(redacted.contains("<USER>"));
        assert!(redacted.contains("<HOST>"));

        // Short 2-letter username ("ed") must NOT mangle words like "disabled" or "media"
        let short_sample = "User ed opened C:\\Users\\ed\\file, audio disabled, media enabled";
        let short_redacted =
            diagnostics::redact_pii_with(short_sample, Some("Ed"), Some(r"C:\Users\ed"), None);
        assert!(short_redacted.contains("disabled"));
        assert!(short_redacted.contains("media"));
        assert!(short_redacted.contains(r"C:\Users\<USER>\file"));
        assert!(short_redacted.contains("User <USER> opened"));
    }

    #[test]
    fn driver_setup_validates_device_id_format() {
        assert!(driver_setup::is_valid_audio_device_id(
            "{0.0.1.00000000}.{12345678-1234-1234-1234-1234567890ab}"
        ));
        assert!(!driver_setup::is_valid_audio_device_id(""));
        assert!(!driver_setup::is_valid_audio_device_id("-Command calc.exe"));
        assert!(!driver_setup::is_valid_audio_device_id("{bad}; calc.exe"));
    }

    #[test]
    fn policy_formats_swd_device_id_without_double_wrapping() {
        let raw = "{0.0.0.00000000}.{11111111-2222-3333-4444-555555555555}";
        let wrapped = policy::format_render_swd_device_id(raw);
        assert!(wrapped.starts_with(r"\\?\SWD#MMDEVAPI#"));
        assert_eq!(policy::format_render_swd_device_id(&wrapped), wrapped);
    }

    #[test]
    fn devices_classify_and_automap_virtual_endpoints() {
        assert_eq!(
            classify_virtual_device("JIMPEE Game (Virtual)", DeviceFlow::Render),
            (true, Some(ChannelId::Game))
        );
        assert_eq!(
            classify_virtual_device("Realtek Speakers", DeviceFlow::Render),
            (false, None)
        );
        let devs = vec![
            AudioDeviceInfo {
                id: "v1".into(),
                name: "CABLE-A Input (VB-Audio)".into(),
                flow: DeviceFlow::Render,
                is_default: false,
                is_virtual: true,
                suggested_channel: Some(ChannelId::Game),
            },
            AudioDeviceInfo {
                id: "v2".into(),
                name: "Virtual Audio Output".into(),
                flow: DeviceFlow::Render,
                is_default: false,
                is_virtual: true,
                suggested_channel: None,
            },
        ];
        let map = auto_map_virtual_endpoints(&devs);
        assert_eq!(map.get(&ChannelId::Game).map(|d| d.id.as_str()), Some("v1"));
        assert_eq!(map.get(&ChannelId::Chat).map(|d| d.id.as_str()), Some("v2"));
    }

    #[test]
    fn engine_soft_clip_is_smooth_and_bounded() {
        assert_eq!(engine::soft_clip(0.5), 0.5);
        assert_eq!(engine::soft_clip(-0.9), -0.9);
        assert_eq!(engine::soft_clip(f32::NAN), 0.0);
        let hi = engine::soft_clip(10.0);
        assert!(hi > 0.99 && hi <= 1.0);
        let lo = engine::soft_clip(-10.0);
        assert!((-1.0..-0.99).contains(&lo));
    }

    #[cfg(windows)]
    #[test]
    fn hotkeys_parse_hotkey_supports_extended_keys_and_minus() {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, VK_F13, VK_F24, VK_LEFT, VK_NUMPAD1, VK_OEM_MINUS,
            VK_SPACE,
        };
        let (mods, vk) = hotkeys::parse_hotkey("Ctrl+Alt+Left").expect("Ctrl+Alt+Left");
        assert_eq!(mods, MOD_NOREPEAT.0 | MOD_CONTROL.0 | MOD_ALT.0);
        assert_eq!(vk, VK_LEFT.0 as u32);

        let (mods_m, vk_m) = hotkeys::parse_hotkey("Ctrl+-").expect("Ctrl+-");
        assert_eq!(mods_m, MOD_NOREPEAT.0 | MOD_CONTROL.0);
        assert_eq!(vk_m, VK_OEM_MINUS.0 as u32);

        assert_eq!(
            hotkeys::parse_hotkey("F13").map(|x| x.1),
            Some(VK_F13.0 as u32)
        );
        assert_eq!(
            hotkeys::parse_hotkey("F24").map(|x| x.1),
            Some(VK_F24.0 as u32)
        );
        assert_eq!(
            hotkeys::parse_hotkey("Numpad1").map(|x| x.1),
            Some(VK_NUMPAD1.0 as u32)
        );
        assert_eq!(
            hotkeys::parse_hotkey("Ctrl+Space").map(|x| x.1),
            Some(VK_SPACE.0 as u32)
        );
        assert!(hotkeys::parse_hotkey("").is_none());
        assert!(hotkeys::parse_hotkey("Ctrl+Alt").is_none());
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    #[ignore = "requires Windows audio endpoints"]
    fn wasapi_devices_and_sessions_enumerate_cleanly() {
        let devices = list_audio_devices();
        assert!(
            !devices.is_empty(),
            "Expected at least one Windows audio device"
        );
        assert!(
            default_physical_render_device(&devices).is_some(),
            "Expected a default physical playback device"
        );
        let sessions = list_audio_sessions(&HashMap::new(), &HashMap::new());
        for s in &sessions {
            assert!(!s.process_name.is_empty());
            assert!(!s.display_name.is_empty());
        }
        let drv = check_driver_status(&audio_core::JimpeeConfig::default());
        assert!(!drv.message.is_empty());
        let apo = check_mic_apo_status(false);
        assert!(!apo.message.is_empty());
    }

    #[test]
    fn studio_trim_fade_normalize_and_wav_roundtrip() {
        // Generate 2 seconds of 440 Hz tone @ 48 kHz (quiet 0.1 amplitude)
        let samples: Vec<f32> = (0..96_000)
            .map(|i| 0.1 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin())
            .collect();
        let params = StudioEditParams {
            start_sec: 0.5,
            end_sec: 1.5,
            fade_in_ms: 50.0,
            fade_out_ms: 50.0,
            gain_db: 0.0,
            normalize: true,
            speed: 1.0,
            loop_preview: false,
        };
        let edited = render_edited_audio(&samples, &params).expect("render_edited_audio");
        assert_eq!(edited.len(), 48_000);
        // Normalized peak should be close to -1 dBFS (~0.891)
        let peak = edited.iter().fold(0.0_f32, |a, &x| a.max(x.abs()));
        assert!(
            (peak - 0.891).abs() < 0.05,
            "Expected normalized peak ~0.891, got {peak}"
        );
        // Fade-in starts near 0, fade-out ends near 0
        assert!(edited[0].abs() < 0.01);
        assert!(edited[edited.len() - 1].abs() < 0.01);

        // Roundtrip through 16-bit WAV -> symphonia decoder
        let tmp =
            std::env::temp_dir().join(format!("jimpee_studio_test_{}.wav", std::process::id()));
        write_wav_16bit(&tmp, &edited, 48_000).expect("write wav");
        let decoded = decode_audio_to_48k_mono(&tmp.to_string_lossy()).expect("decode wav");
        assert_eq!(decoded.len(), 48_000);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    #[ignore = "requires external tools/GPU/network"]
    fn soundboard_all_codecs_decode_wav_mp3_ogg_flac_m4a() {
        let tools = check_studio_tools();
        let ffmpeg = tools
            .ffmpeg_path
            .expect("ffmpeg.exe must be installed in %LOCALAPPDATA%\\JIMPEE\\tools");
        let dir = std::env::temp_dir().join(format!("jimpee_codecs_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        // Generate source 1s 440Hz stereo 44.1kHz WAV then transcode to MP3, OGG, FLAC, M4A
        let src_wav = dir.join("tone.wav");
        let status = std::process::Command::new(&ffmpeg)
            .args([
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100:duration=1",
                "-ac",
                "2",
                &src_wav.to_string_lossy(),
            ])
            .status()
            .expect("ffmpeg wav gen");
        assert!(status.success(), "ffmpeg wav generation failed");

        let cases: [(&str, &[&str]); 5] = [
            ("wav", &[]),
            ("mp3", &["-c:a", "libmp3lame", "-b:a", "192k"]),
            ("ogg", &["-c:a", "libvorbis", "-q:a", "4"]),
            ("flac", &["-c:a", "flac"]),
            ("m4a", &["-c:a", "aac", "-b:a", "128k"]),
        ];

        for (ext, extra) in cases {
            let p = if ext == "wav" {
                src_wav.clone()
            } else {
                let out = dir.join(format!("tone.{ext}"));
                let mut cmd = std::process::Command::new(&ffmpeg);
                cmd.args(["-loglevel", "error", "-y", "-i", &src_wav.to_string_lossy()]);
                cmd.args(extra);
                cmd.arg(&out);
                let st = cmd.status().expect("ffmpeg transcode");
                assert!(st.success(), "ffmpeg transcode failed for .{ext}");
                out
            };

            let pcm = decode_audio_to_48k_mono(&p.to_string_lossy())
                .unwrap_or_else(|e| panic!("symphonia failed to decode .{ext}: {e}"));
            let peak = pcm.iter().fold(0.0_f32, |a, &x| a.max(x.abs()));
            assert!(
                pcm.len() >= 44_000 && pcm.len() <= 52_000,
                "Expected ~48000 samples for .{ext}, got {}",
                pcm.len()
            );
            assert!(peak > 0.05, "Expected audible peak for .{ext}, got {peak}");
            println!(
                "[PASS] Codec .{ext}: decoded {} samples @ 48kHz, peak={peak:.3}",
                pcm.len()
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires external tools/GPU/network"]
    fn studio_ytdlp_download_edit_and_all_exports_end_to_end() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let tools = check_studio_tools();
        assert!(tools.ready(), "yt-dlp and ffmpeg must be installed");
        let ffmpeg = tools.ffmpeg_path.clone().unwrap();

        let dir = std::env::temp_dir().join(format!("jimpee_studio_e2e_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sample_mp4 = dir.join("sample_clip.mp4");

        // Create a real 3-second H.264 + AAC test video
        let st = std::process::Command::new(&ffmpeg)
            .args([
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=3:size=640x360:rate=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=523.25:sample_rate=48000:duration=3",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                "-movflags",
                "+faststart",
                &sample_mp4.to_string_lossy(),
            ])
            .status()
            .expect("ffmpeg test mp4");
        assert!(st.success(), "Failed to build synthetic test MP4");
        let mp4_bytes = Arc::new(std::fs::read(&sample_mp4).expect("read test mp4"));

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
        listener.set_nonblocking(true).ok();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let body_bg = mp4_bytes.clone();

        let srv = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_nonblocking(false);
                    let mut req = [0u8; 2048];
                    let _ = stream.read(&mut req);
                    let req_str = String::from_utf8_lossy(&req);
                    let is_head = req_str.starts_with("HEAD ");
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body_bg.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    if !is_head {
                        let _ = stream.write_all(&body_bg);
                    }
                    let _ = stream.flush();
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        });

        let url = format!("http://127.0.0.1:{port}/jimpee_test_video.mp4");

        let mut progress_hits = 0usize;
        let audio_media = download_youtube_media(&url, false, None, |p, msg| {
            progress_hits += 1;
            println!("  [Audio DL {:.0}%] {msg}", p * 100.0);
        })
        .expect("Audio-only yt-dlp download failed");
        assert!(progress_hits >= 2);
        assert!(!audio_media.has_video);
        assert!((audio_media.duration_sec - 3.0).abs() < 0.3);
        assert_eq!(audio_media.waveform_peaks.len(), 512);
        let max_peak = audio_media
            .waveform_peaks
            .iter()
            .copied()
            .fold(0.0_f32, f32::max);
        assert!(max_peak > 0.05);
        let _ = std::fs::remove_file(&audio_media.source_path);

        let video_media = download_youtube_media(&url, true, None, |p, msg| {
            println!("  [Video DL {:.0}%] {msg}", p * 100.0);
        })
        .expect("Video+Audio yt-dlp download failed");
        assert!(video_media.has_video);
        assert!((video_media.duration_sec - 3.0).abs() < 0.3);

        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();

        let params = StudioEditParams {
            start_sec: 0.5,
            end_sec: 2.0,
            fade_in_ms: 40.0,
            fade_out_ms: 40.0,
            gain_db: 0.0,
            normalize: true,
            speed: 1.25,
            loop_preview: false,
        };

        let sb_wav = export_clip_for_soundboard(&video_media, &params, "JIMPEE_E2E_Test")
            .expect("export_clip_for_soundboard failed");
        let sb_pcm = decode_audio_to_48k_mono(&sb_wav).expect("decode exported soundboard wav");
        let sb_dur = sb_pcm.len() as f32 / 48_000.0;
        assert!((sb_dur - 1.20).abs() < 0.08);
        let _ = std::fs::remove_file(&sb_wav);

        let mp3_path = export_clip_mp3(&video_media, &params, "JIMPEE_E2E_Test")
            .expect("export_clip_mp3 failed");
        let mp3_pcm = decode_audio_to_48k_mono(&mp3_path).expect("decode exported mp3");
        assert!(mp3_pcm.len() > 48_000);
        let _ = std::fs::remove_file(&mp3_path);

        let mp4_path = export_trimmed_video(&video_media, &params, "JIMPEE_E2E_Test")
            .expect("export_trimmed_video failed");
        let ffprobe = ffmpeg.parent().unwrap().join("ffprobe.exe");
        let probe_out = std::process::Command::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type",
                "-of",
                "csv=p=0",
                &mp4_path,
            ])
            .output()
            .expect("ffprobe trimmed mp4");
        let streams = String::from_utf8_lossy(&probe_out.stdout);
        assert!(streams.contains("video"));
        assert!(streams.contains("audio"));
        let mp4_size = std::fs::metadata(&mp4_path).map(|m| m.len()).unwrap_or(0);
        assert!(mp4_size > 10_000);
        let _ = std::fs::remove_file(&mp4_path);
        let _ = std::fs::remove_file(&video_media.source_path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires Windows audio hardware and global hotkeys"]
    fn soundboard_live_playback_pacing_overlap_stop_and_ipc() {
        use audio_core::{SoundClip, SoundboardConfig};
        use std::time::{Duration, Instant};

        let tmp_wav =
            std::env::temp_dir().join(format!("jimpee_sb_live_{}.wav", std::process::id()));
        let len = (0.35 * 48_000.0) as usize;
        let samples: Vec<f32> = (0..len)
            .map(|i| 0.03 * (2.0 * std::f32::consts::PI * 330.0 * i as f32 / 48_000.0).sin())
            .collect();
        write_wav_16bit(&tmp_wav, &samples, 48_000).expect("write test wav");

        let mut cfg = SoundboardConfig {
            monitor_enabled: true,
            monitor_volume: 0.02,
            mic_volume: 0.85,
            overlap_sounds: false,
            ..Default::default()
        };

        let player = SoundboardPlayer::start(&cfg, None);
        let clip_a = SoundClip {
            id: "test_a".into(),
            name: "Test A".into(),
            path: tmp_wav.to_string_lossy().to_string(),
            volume: 1.0,
            hotkey: "F8".into(),
            color_index: 0,
        };
        let clip_b = SoundClip {
            id: "test_b".into(),
            name: "Test B".into(),
            path: tmp_wav.to_string_lossy().to_string(),
            volume: 1.0,
            hotkey: "Numpad1".into(),
            color_index: 1,
        };

        let t0 = Instant::now();
        player.play_clip(clip_a.clone());
        let mut saw_playing = false;
        while t0.elapsed() < Duration::from_secs(2) {
            let rt = player.runtime_state();
            if rt.playing_progress.contains_key("test_a") {
                saw_playing = true;
            } else if saw_playing {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let elapsed = t0.elapsed().as_secs_f32();
        assert!(saw_playing);
        assert!((0.25..=0.70).contains(&elapsed));

        cfg.overlap_sounds = true;
        player.update_settings(&cfg, None);
        player.play_clip(clip_a.clone());
        player.play_clip(clip_b.clone());
        std::thread::sleep(Duration::from_millis(45));
        assert_eq!(player.runtime_state().playing_progress.len(), 2);
        player.stop_all();
        std::thread::sleep(Duration::from_millis(20));
        assert!(player.runtime_state().playing_progress.is_empty());

        let preview = StudioPreviewPlayer::start(None);
        let media = LoadedStudioMedia {
            title: "Preview Test".into(),
            source_path: tmp_wav.to_string_lossy().to_string(),
            has_video: false,
            duration_sec: 0.35,
            samples_48k: std::sync::Arc::new(samples),
            waveform_peaks: vec![0.03; 512],
        };
        let p_params = StudioEditParams {
            start_sec: 0.05,
            end_sec: 0.35,
            normalize: false,
            ..Default::default()
        };
        preview.play_selection(&media, &p_params, None);
        std::thread::sleep(Duration::from_millis(90));
        let st = preview.state();
        assert!(st.is_playing);
        assert!(st.playhead_sec > 0.06);
        preview.stop();
        assert!(!preview.state().is_playing);

        let hk_cfg = audio_core::HotkeyConfig::default();
        let sb_hk_cfg = SoundboardConfig {
            stop_hotkey: "Ctrl+Alt+S".into(),
            clips: vec![clip_a, clip_b],
            ..Default::default()
        };
        let clips_hk_cfg = audio_core::ClipsConfig::default();
        let hk_mgr =
            GlobalHotkeyManager::start(hk_cfg, sb_hk_cfg, clips_hk_cfg, Default::default(), |_| {});
        hk_mgr.signal_stop();
        drop(hk_mgr);

        drop(player);
        drop(preview);
        let _ = std::fs::remove_file(&tmp_wav);
    }

    #[test]
    #[ignore = "requires live GitHub network access"]
    fn updater_live_github_check() {
        let live = check_for_updates(GITHUB_REPO, CURRENT_VERSION);
        match &live {
            UpdateCheckResult::UpToDate(v) => println!("[PASS] Live GitHub check: UpToDate (v{v})"),
            UpdateCheckResult::Available(u) => {
                println!(
                    "[PASS] Live GitHub check: Available (v{})",
                    u.latest_version
                )
            }
            UpdateCheckResult::NoReleasesYet => {
                println!("[PASS] Live GitHub check: Connected to {GITHUB_REPO} (no releases yet)")
            }
            UpdateCheckResult::Error(e) => panic!("Live GitHub check failed unexpectedly: {e}"),
        }
    }

    #[test]
    #[ignore = "requires external tools/GPU/network"]
    fn clips_gpu_instant_replay_save_thumbnail_and_discord_10mb_end_to_end() {
        let enc = detect_gpu_encoder();
        assert!(!enc.codec.is_empty());

        let tmp_dir = std::env::temp_dir().join(format!("jimpee_clips_e2e_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let cfg = audio_core::ClipsConfig {
            enabled: true,
            buffer_seconds: 15,
            replay_mode: audio_core::ReplayMode::Always,
            fps: 60,
            max_height: 1080,
            quality: "Balanced".into(),
            capture_desktop_audio: true,
            capture_mic_audio: true,
            save_sound: false,
            output_dir: tmp_dir.to_string_lossy().to_string(),
            ..Default::default()
        };

        let rec = ClipRecorder::new(&cfg, None, None);
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(6) {
            let rt = rec.runtime_state();
            if rt.running && rt.buffered_seconds >= 5.2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }

        let rt = rec.runtime_state();
        assert!(
            rt.running,
            "ClipRecorder should be running (last_error={})",
            rt.last_error
        );

        let saved = rec.save_replay().expect("save_replay failed");
        assert!(saved.size_bytes > 20_000);
        assert!(saved.duration_sec >= 1.5);
        assert!(saved
            .thumb_path
            .as_ref()
            .is_some_and(|p| std::path::Path::new(p).exists()));

        let ffmpeg = check_studio_tools().ffmpeg_path.unwrap();
        let ffprobe = ffmpeg.parent().unwrap().join("ffprobe.exe");
        let probe = std::process::Command::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name",
                "-of",
                "csv=p=0",
                &saved.path,
            ])
            .output()
            .expect("ffprobe saved clip");
        let streams = String::from_utf8_lossy(&probe.stdout);
        assert!(streams.contains("video"));
        assert!(streams.contains("audio"));

        let listed = list_saved_clips(&cfg.output_dir);
        assert_eq!(listed.len(), 1);

        let editor_media = load_clip_for_editor(&saved.path).expect("load_clip_for_editor failed");
        assert!(!editor_media.filmstrip.is_empty());
        assert!(editor_media.initial_preview.is_some());
        let seek_frame =
            extract_preview_frame_rgb(&saved.path, 1.0).expect("extract_preview_frame_rgb failed");
        assert_eq!(seek_frame.width, 640);
        assert_eq!(seek_frame.height, 360);

        let disc = export_clip_for_discord_tier(
            &saved.path,
            0.5,
            saved.duration_sec.min(3.5),
            DiscordTier::Free10Mb,
        )
        .expect("export_clip_for_discord_tier failed");
        assert!(disc.is_discord_compressed);
        assert!(disc.size_bytes > 10_000 && disc.size_bytes < 10 * 1024 * 1024);

        let _com = crate::com::ComGuard::init_mta();
        let data_obj = crate::file_drag::create_shell_file_data_object(&disc.path)
            .expect("Native Shell IDataObject for DoDragDrop failed");
        drop(data_obj);

        drop(rec);
        delete_clip_file(&saved.path).expect("delete saved clip");
        delete_clip_file(&disc.path).expect("delete discord clip");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn single_instance_wake_event_signals_primary() {
        let name = format!("Local\\JIMPEE_Test_Wake_{}", std::process::id());
        let primary = match SingleInstanceGuard::acquire_or_signal_named(&name) {
            SingleInstanceStatus::Primary(g) => g,
            SingleInstanceStatus::SignaledExisting => panic!("Expected primary guard"),
        };
        assert!(!primary.poll_wake_signal(), "No wake signal yet");

        match SingleInstanceGuard::acquire_or_signal_named(&name) {
            SingleInstanceStatus::SignaledExisting => {}
            SingleInstanceStatus::Primary(_) => panic!("Expected SignaledExisting"),
        }
        assert!(
            primary.poll_wake_signal(),
            "Primary must receive wake signal"
        );
        assert!(
            !primary.poll_wake_signal(),
            "Auto-reset event must clear after poll"
        );
    }
}
