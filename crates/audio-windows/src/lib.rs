pub mod clips;
pub mod com;
pub mod devices;
pub mod diagnostics;
pub mod driver_setup;
pub mod engine;
pub mod file_drag;
pub mod hotkeys;
pub mod pacing;
pub mod policy;
pub mod sessions;
pub mod soundboard;
pub mod studio;
pub mod updater;
pub mod window_ops;

pub use clips::{
    clips_output_dir, compress_clip_for_discord, delete_clip_file, detect_gpu_encoder,
    export_clip_for_discord_tier, extract_preview_frame_rgb, list_saved_clips,
    load_clip_for_editor, open_clip_in_player, play_clip_saved_chime, reveal_clip_in_explorer,
    ClipEditorMedia, ClipRecorder, ClipVideoPlayer, ClipsRuntimeState, DiscordTier,
    GpuEncoderInfo, RgbFrame, SavedClipInfo,
};
pub use file_drag::{copy_file_to_clipboard, start_native_file_drag};
pub use devices::{
    auto_map_virtual_endpoints, classify_virtual_device, default_physical_capture_device,
    default_physical_render_device, list_audio_devices, resolve_endpoints, EndpointPlan,
    PlanWatcher,
};
pub use diagnostics::{
    build_github_issue_url, collect_diagnostics, format_github_issue_markdown, redact_usernames,
    DiagnosticSnapshot,
};
pub use driver_setup::{
    check_driver_status, check_mic_apo_status, install_mic_apo, install_virtual_drivers,
    uninstall_mic_apo, windows_boot_unix_secs,
};
pub use engine::AudioEngine;
pub use hotkeys::{GlobalHotkeyManager, HotkeyAction};
pub use policy::{set_default_audio_endpoint, set_process_audio_endpoint};
pub use sessions::{list_audio_sessions, sync_session_volumes};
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
    open_url_in_browser, parse_github_release_json, parse_sha256_for_asset,
    set_start_with_windows, verify_checksum, UpdateCheckResult, UpdateInfo, CURRENT_VERSION, GITHUB_REPO,
};
pub use window_ops::{
    find_process_main_hwnd, is_window_visible, post_close_window, restore_and_focus_window,
    SingleInstanceGuard, SingleInstanceStatus,
};

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn wasapi_devices_and_sessions_enumerate_cleanly() {
        let devices = list_audio_devices();
        assert!(!devices.is_empty(), "Expected at least one Windows audio device");
        assert!(
            default_physical_render_device(&devices).is_some(),
            "Expected a default physical playback device"
        );
        let sessions = list_audio_sessions(&HashMap::new(), &HashMap::new());
        for s in &sessions {
            assert!(!s.process_name.is_empty());
            assert!(!s.display_name.is_empty());
        }
        let drv = check_driver_status();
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
        assert!((peak - 0.891).abs() < 0.05, "Expected normalized peak ~0.891, got {peak}");
        // Fade-in starts near 0, fade-out ends near 0
        assert!(edited[0].abs() < 0.01);
        assert!(edited[edited.len() - 1].abs() < 0.01);

        // Roundtrip through 16-bit WAV -> symphonia decoder
        let tmp = std::env::temp_dir().join(format!("jimpee_studio_test_{}.wav", std::process::id()));
        write_wav_16bit(&tmp, &edited, 48_000).expect("write wav");
        let decoded = decode_audio_to_48k_mono(&tmp.to_string_lossy()).expect("decode wav");
        assert_eq!(decoded.len(), 48_000);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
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
                "-loglevel", "error", "-y", "-f", "lavfi", "-i",
                "sine=frequency=440:sample_rate=44100:duration=1",
                "-ac", "2", &src_wav.to_string_lossy(),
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
            println!("[PASS] Codec .{ext}: decoded {} samples @ 48kHz, peak={peak:.3}", pcm.len());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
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
                "-loglevel", "error", "-y",
                "-f", "lavfi", "-i", "testsrc=duration=3:size=640x360:rate=30",
                "-f", "lavfi", "-i", "sine=frequency=523.25:sample_rate=48000:duration=3",
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-b:a", "128k",
                "-movflags", "+faststart",
                &sample_mp4.to_string_lossy(),
            ])
            .status()
            .expect("ffmpeg test mp4");
        assert!(st.success(), "Failed to build synthetic test MP4");
        let mp4_bytes = Arc::new(std::fs::read(&sample_mp4).expect("read test mp4"));

        // Serve the test MP4 over a real local HTTP server so yt-dlp executes its full download pipeline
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

        // 1. Test Audio Only download mode (yt-dlp -> FFmpeg 48kHz mono WAV -> waveform)
        let mut progress_hits = 0usize;
        let audio_media = download_youtube_media(&url, false, None, |p, msg| {
            progress_hits += 1;
            println!("  [Audio DL {:.0}%] {msg}", p * 100.0);
        })
        .expect("Audio-only yt-dlp download failed");
        assert!(progress_hits >= 2, "Expected progress updates during Audio download");
        assert!(!audio_media.has_video);
        assert!(
            (audio_media.duration_sec - 3.0).abs() < 0.3,
            "Expected ~3.0s audio duration, got {}",
            audio_media.duration_sec
        );
        assert_eq!(audio_media.waveform_peaks.len(), 512);
        let max_peak = audio_media.waveform_peaks.iter().copied().fold(0.0_f32, f32::max);
        assert!(max_peak > 0.05, "Expected non-zero waveform peaks, got {max_peak}");
        let _ = std::fs::remove_file(&audio_media.source_path);
        println!("[PASS] Studio Audio-Only Download: {:.2}s, peak={max_peak:.2}", audio_media.duration_sec);

        // 2. Test Video + Audio MP4 download mode
        let video_media = download_youtube_media(&url, true, None, |p, msg| {
            println!("  [Video DL {:.0}%] {msg}", p * 100.0);
        })
        .expect("Video+Audio yt-dlp download failed");
        assert!(video_media.has_video);
        assert!((video_media.duration_sec - 3.0).abs() < 0.3);
        println!("[PASS] Studio Video+Audio MP4 Download: {:.2}s", video_media.duration_sec);

        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();

        // 3. Test Studio editing params: trim 0.5s..2.0s (1.5s) at 1.25x speed (= 1.20s), normalize + fades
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

        // 3a. Export directly to Soundboard WAV
        let sb_wav = export_clip_for_soundboard(&video_media, &params, "JIMPEE_E2E_Test")
            .expect("export_clip_for_soundboard failed");
        let sb_pcm = decode_audio_to_48k_mono(&sb_wav).expect("decode exported soundboard wav");
        let sb_dur = sb_pcm.len() as f32 / 48_000.0;
        assert!(
            (sb_dur - 1.20).abs() < 0.08,
            "Expected ~1.20s Soundboard WAV at 1.25x, got {sb_dur:.2}s"
        );
        let _ = std::fs::remove_file(&sb_wav);
        println!("[PASS] Export to Soundboard WAV: {sb_dur:.2}s decoded cleanly");

        // 3b. Export MP3
        let mp3_path = export_clip_mp3(&video_media, &params, "JIMPEE_E2E_Test")
            .expect("export_clip_mp3 failed");
        let mp3_pcm = decode_audio_to_48k_mono(&mp3_path).expect("decode exported mp3");
        assert!(mp3_pcm.len() > 48_000, "Exported MP3 too short");
        let _ = std::fs::remove_file(&mp3_path);
        println!("[PASS] Export MP3: {} samples decoded cleanly", mp3_pcm.len());

        // 3c. Export Trimmed Video MP4 + verify via ffprobe
        let mp4_path = export_trimmed_video(&video_media, &params, "JIMPEE_E2E_Test")
            .expect("export_trimmed_video failed");
        let ffprobe = ffmpeg.parent().unwrap().join("ffprobe.exe");
        let probe_out = std::process::Command::new(&ffprobe)
            .args([
                "-v", "error", "-show_entries", "stream=codec_type", "-of", "csv=p=0",
                &mp4_path,
            ])
            .output()
            .expect("ffprobe trimmed mp4");
        let streams = String::from_utf8_lossy(&probe_out.stdout);
        assert!(streams.contains("video"), "Exported MP4 missing video stream: {streams}");
        assert!(streams.contains("audio"), "Exported MP4 missing audio stream: {streams}");
        let mp4_size = std::fs::metadata(&mp4_path).map(|m| m.len()).unwrap_or(0);
        assert!(mp4_size > 10_000, "Exported MP4 unexpectedly tiny: {mp4_size}");
        let _ = std::fs::remove_file(&mp4_path);
        let _ = std::fs::remove_file(&video_media.source_path);
        let _ = std::fs::remove_dir_all(&dir);
        println!("[PASS] Export Trimmed Video MP4: {mp4_size} bytes (video + audio verified by ffprobe)");
    }

    #[test]
    fn soundboard_live_playback_pacing_overlap_stop_and_ipc() {
        use audio_core::{SoundClip, SoundboardConfig};
        use std::time::{Duration, Instant};

        // Write a tiny 0.35s quiet test WAV (-30 dB tone)
        let tmp_wav = std::env::temp_dir().join(format!("jimpee_sb_live_{}.wav", std::process::id()));
        let len = (0.35 * 48_000.0) as usize;
        let samples: Vec<f32> = (0..len)
            .map(|i| 0.03 * (2.0 * std::f32::consts::PI * 330.0 * i as f32 / 48_000.0).sin())
            .collect();
        write_wav_16bit(&tmp_wav, &samples, 48_000).expect("write test wav");

        let mut cfg = SoundboardConfig::default();
        cfg.monitor_enabled = true;
        cfg.monitor_volume = 0.02; // Whisper-quiet so live WASAPI monitor path executes cleanly
        cfg.mic_volume = 0.85;
        cfg.overlap_sounds = false;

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

        // 1. Play clip A and verify accurate drift-free wall-clock pacing (~0.35s)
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
        assert!(saw_playing, "Soundboard clip A never entered playing state");
        assert!(
            elapsed >= 0.25 && elapsed <= 0.70,
            "Drift-free pacing check failed: 0.35s clip finished in {elapsed:.3}s"
        );
        println!(
            "[PASS] Soundboard live playback + WASAPI monitor + drift-free pacing: 0.35s clip finished in {elapsed:.3}s (APO SB ready={})",
            player.runtime_state().apo_soundboard_ready
        );

        // 2. Test Overlap = true (both clips playing simultaneously) & stop_all()
        cfg.overlap_sounds = true;
        player.update_settings(&cfg, None);
        player.play_clip(clip_a.clone());
        player.play_clip(clip_b.clone());
        std::thread::sleep(Duration::from_millis(45));
        let rt_overlap = player.runtime_state();
        assert_eq!(
            rt_overlap.playing_progress.len(),
            2,
            "Expected 2 overlapping voices, got {:?}",
            rt_overlap.playing_progress
        );
        player.stop_all();
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            player.runtime_state().playing_progress.is_empty(),
            "stop_all() must immediately clear all active voices"
        );
        println!("[PASS] Soundboard overlap (2 simultaneous voices) + instant stop_all()");

        // 3. Test StudioPreviewPlayer live playback + playhead advance + stop
        let preview = StudioPreviewPlayer::start(None);
        let media = LoadedStudioMedia {
            title: "Preview Test".into(),
            source_path: tmp_wav.to_string_lossy().to_string(),
            has_video: false,
            duration_sec: 0.35,
            samples_48k: std::sync::Arc::new(samples),
            waveform_peaks: vec![0.03; 512],
        };
        let mut p_params = StudioEditParams::default();
        p_params.start_sec = 0.05;
        p_params.end_sec = 0.35;
        p_params.normalize = false;
        preview.play_selection(&media, &p_params, None);
        std::thread::sleep(Duration::from_millis(90));
        let st = preview.state();
        assert!(st.is_playing, "StudioPreviewPlayer should be playing");
        assert!(
            st.playhead_sec > 0.06,
            "Expected playhead to advance past 0.06s, got {}",
            st.playhead_sec
        );
        preview.stop();
        assert!(!preview.state().is_playing, "StudioPreviewPlayer should stop immediately");
        println!(
            "[PASS] StudioPreviewPlayer WASAPI playback + live playhead ({:.3}s) + stop",
            st.playhead_sec
        );

        // 4. Test GlobalHotkeyManager registration with Soundboard clip hotkeys + StopSoundboard
        let hk_cfg = audio_core::HotkeyConfig::default();
        let mut sb_hk_cfg = SoundboardConfig::default();
        sb_hk_cfg.stop_hotkey = "Ctrl+Alt+S".into();
        sb_hk_cfg.clips = vec![clip_a, clip_b];
        let clips_hk_cfg = audio_core::ClipsConfig::default();
        let hk_mgr = GlobalHotkeyManager::start(hk_cfg, sb_hk_cfg, clips_hk_cfg, |_| {});
        hk_mgr.signal_stop();
        drop(hk_mgr);
        println!("[PASS] GlobalHotkeyManager Soundboard hotkeys (F8, Numpad1, Ctrl+Alt+S) registered cleanly");

        drop(player);
        drop(preview);
        let _ = std::fs::remove_file(&tmp_wav);
    }

    #[test]
    fn updater_semver_json_checksum_and_live_github_check() {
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

        let checksums = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  JIMPEE-windows-x64.zip\n";
        let hash = parse_sha256_for_asset(checksums, "JIMPEE-windows-x64.zip").expect("parse sha256");
        assert_eq!(
            hash,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        );

        // Live check against iicefreeeze/JIMPEE (succeeds cleanly whether 0 releases or >=1 release)
        let live = check_for_updates(GITHUB_REPO, CURRENT_VERSION);
        match &live {
            UpdateCheckResult::UpToDate(v) => println!("[PASS] Live GitHub check: UpToDate (v{v})"),
            UpdateCheckResult::Available(u) => println!("[PASS] Live GitHub check: Available (v{})", u.latest_version),
            UpdateCheckResult::NoReleasesYet => println!("[PASS] Live GitHub check: Connected to {GITHUB_REPO} (no releases published yet)"),
            UpdateCheckResult::Error(e) => panic!("Live GitHub check failed unexpectedly: {e}"),
        }
    }

    #[test]
    fn clips_gpu_instant_replay_save_thumbnail_and_discord_10mb_end_to_end() {
        let enc = detect_gpu_encoder();
        println!(
            "[INFO] Detected Clip GPU Encoder: {} ({}, hw={})",
            enc.label, enc.codec, enc.is_hardware
        );
        assert!(!enc.codec.is_empty());

        let tmp_dir = std::env::temp_dir().join(format!("jimpee_clips_e2e_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let mut cfg = audio_core::ClipsConfig::default();
        cfg.enabled = true;
        cfg.buffer_seconds = 15;
        cfg.fps = 60;
        cfg.max_height = 1080;
        cfg.quality = "Balanced".into();
        cfg.capture_desktop_audio = true;
        cfg.capture_mic_audio = true;
        cfg.save_sound = false;
        cfg.output_dir = tmp_dir.to_string_lossy().to_string();

        let rec = ClipRecorder::new(&cfg, None, None);
        // Wait for GPU ddagrab + NVENC + WASAPI audio to record ~5.5 seconds (>=2 HLS segments)
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(6) {
            let rt = rec.runtime_state();
            if rt.running && rt.buffered_seconds >= 5.2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }

        let rt = rec.runtime_state();
        assert!(rt.running, "ClipRecorder should be running (last_error={})", rt.last_error);

        let save_t0 = std::time::Instant::now();
        let saved = rec.save_replay().expect("save_replay failed");
        let save_ms = save_t0.elapsed().as_millis();
        println!(
            "[PASS] Instant Replay Saved in {save_ms} ms: '{}' ({:.2}s, {} bytes, thumb={:?})",
            saved.name, saved.duration_sec, saved.size_bytes, saved.thumb_path
        );
        assert!(saved.size_bytes > 20_000, "Saved MP4 unexpectedly small: {}", saved.size_bytes);
        assert!(saved.duration_sec >= 1.5, "Saved MP4 too short: {}", saved.duration_sec);
        assert!(
            saved.thumb_path.as_ref().is_some_and(|p| std::path::Path::new(p).exists()),
            "Thumbnail PNG was not generated"
        );

        // Verify both H.264 video + AAC audio streams exist via ffprobe
        let ffmpeg = check_studio_tools().ffmpeg_path.unwrap();
        let ffprobe = ffmpeg.parent().unwrap().join("ffprobe.exe");
        let probe = std::process::Command::new(&ffprobe)
            .args([
                "-v", "error", "-show_entries", "stream=codec_type,codec_name", "-of", "csv=p=0",
                &saved.path,
            ])
            .output()
            .expect("ffprobe saved clip");
        let streams = String::from_utf8_lossy(&probe.stdout);
        println!("[PASS] Saved Replay Streams:\n{}", streams.trim());
        assert!(streams.contains("video"), "Replay MP4 missing video stream: {streams}");
        assert!(streams.contains("audio"), "Replay MP4 missing audio stream: {streams}");

        // Verify gallery listing discovers the saved clip
        let listed = list_saved_clips(&cfg.output_dir);
        assert_eq!(listed.len(), 1);

        // Test 1-click Discord <10MB GPU compression & Clip Video Editor backend (filmstrip + seek + tier export + OLE IDataObject)
        let editor_media = load_clip_for_editor(&saved.path).expect("load_clip_for_editor failed");
        assert!(
            !editor_media.filmstrip.is_empty(),
            "Expected non-empty filmstrip frames"
        );
        assert!(editor_media.initial_preview.is_some(), "Expected initial preview frame");
        let seek_frame = extract_preview_frame_rgb(&saved.path, 1.0).expect("extract_preview_frame_rgb failed");
        assert_eq!(seek_frame.width, 640);
        assert_eq!(seek_frame.height, 360);
        println!(
            "[PASS] Clip Video Editor: {} filmstrip tiles + 640x360 seek frame + {} audio samples",
            editor_media.filmstrip.len(),
            editor_media.audio_samples_48k.len()
        );

        let disc = export_clip_for_discord_tier(&saved.path, 0.5, saved.duration_sec.min(3.5), DiscordTier::Free10Mb)
            .expect("export_clip_for_discord_tier failed");
        println!(
            "[PASS] Discord 10MB Tier Export: '{}' ({:.2}s, {:.2} MB, under_10mb={})",
            disc.name,
            disc.duration_sec,
            disc.size_bytes as f64 / (1024.0 * 1024.0),
            disc.size_bytes < 10 * 1024 * 1024
        );
        assert!(disc.is_discord_compressed);
        assert!(disc.size_bytes > 10_000 && disc.size_bytes < 10 * 1024 * 1024);

        // Verify native Windows Shell IDataObject creation for OLE DoDragDrop to Discord
        let _com = crate::com::ComGuard::init_mta();
        let data_obj = crate::file_drag::create_shell_file_data_object(&disc.path)
            .expect("Native Shell IDataObject for DoDragDrop failed");
        drop(data_obj);
        println!("[PASS] Native Windows Shell IDataObject (OLE DoDragDrop to Discord) created cleanly");

        // Clean shutdown & cleanup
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
        assert!(primary.poll_wake_signal(), "Primary must receive wake signal");
        assert!(!primary.poll_wake_signal(), "Auto-reset event must clear after poll");
    }
}
