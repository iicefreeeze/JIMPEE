//! The recorder from end to end, on a moving test picture instead of the screen.
//! Skipped on computers without FFmpeg.

use super::*;
use crate::clips_game_watch::{GameProbe, GameProcessState};
use crate::clips_overlay::{ActiveGameInfo, DetectedGame};
use crate::clips_screen::MonitorId;
use audio_core::ReplayStorage;

#[derive(Default)]
struct Desktop {
    front: Option<(u32, &'static str)>,
    /// Where the window in front is
    monitor: MonitorId,
    closed: Vec<u32>,
    popups: Vec<(String, String)>,
}

struct FakeProbe(Arc<Mutex<Desktop>>);

impl GameProbe for FakeProbe {
    fn foreground_game(&mut self, _cfg: &ClipsConfig) -> Option<DetectedGame> {
        let desktop = self.0.lock();
        let (pid, name) = desktop.front?;
        Some(DetectedGame {
            pid,
            info: ActiveGameInfo {
                exe_name: format!("{name}.exe"),
                display_name: name.to_string(),
                safe_prefix: name.to_string(),
                is_fullscreen: true,
                monitor: desktop.monitor,
            },
        })
    }

    fn state(&mut self, pid: u32) -> GameProcessState {
        if self.0.lock().closed.contains(&pid) {
            GameProcessState::Exited
        } else {
            GameProcessState::Running
        }
    }

    fn forget(&mut self, _pid: u32) {}
}

fn ffmpeg_on_this_computer() -> Option<PathBuf> {
    let given = std::env::var_os("JIMPEE_TEST_FFMPEG").map(PathBuf::from);
    let on_path = || {
        let name = format!("ffmpeg{}", std::env::consts::EXE_SUFFIX);
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(&name))
            .find(|p| p.is_file())
    };
    given.or_else(on_path)
}

struct Rig {
    recorder: ClipRecorder,
    desktop: Arc<Mutex<Desktop>>,
    cfg: ClipsConfig,
    dir: PathBuf,
    ffmpeg: PathBuf,
}

impl Rig {
    /// `None` when there is no FFmpeg to test with.
    fn new(name: &str, change: impl FnOnce(&mut ClipsConfig, &Path)) -> Option<Self> {
        let Some(ffmpeg) = ffmpeg_on_this_computer() else {
            eprintln!("skipped: no FFmpeg on this computer");
            return None;
        };
        let dir =
            std::env::temp_dir().join(format!("jimpee_recorder_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("clips")).unwrap();
        let mut cfg = ClipsConfig {
            enabled: true,
            encoder_preference: "cpu".into(),
            buffer_seconds: 60,
            fps: 30,
            save_sound: false,
            show_save_overlay: false,
            output_dir: dir.join("clips").to_string_lossy().into_owned(),
            ..Default::default()
        };
        change(&mut cfg, &dir);
        let desktop = Arc::new(Mutex::new(Desktop::default()));
        let recorder = ClipRecorder::with_parts(
            &cfg,
            None,
            None,
            RecorderParts {
                probe: Box::new(FakeProbe(desktop.clone())),
                // A picture of its own for each screen
                video_source: Some(Box::new(|monitor| {
                    let width = if monitor == 2 { 480 } else { 320 };
                    format!("testsrc2=s={width}x180:r=30,realtime")
                })),
                show_popup: Box::new({
                    let desktop = desktop.clone();
                    move |title, text| {
                        let popup = (title.to_string(), text.to_string());
                        desktop.lock().popups.push(popup);
                    }
                }),
                ffmpeg: Some(ffmpeg.clone()),
                buffer_dir: dir.join("clips_buffer"),
                poll: Duration::from_millis(100),
                save_after_close: Duration::from_secs(4),
            },
        );
        Some(Self {
            recorder,
            desktop,
            cfg,
            dir,
            ffmpeg,
        })
    }

    fn open_game(&self, pid: u32, name: &'static str) {
        self.desktop.lock().front = Some((pid, name));
    }

    fn close_game(&self, pid: u32) {
        let mut desktop = self.desktop.lock();
        desktop.front = None;
        desktop.closed.push(pid);
    }

    fn wait_until(
        &self,
        what: &str,
        ready: impl Fn(&ClipsRuntimeState) -> bool,
    ) -> ClipsRuntimeState {
        let start = Instant::now();
        loop {
            let rt = self.recorder.runtime_state();
            if ready(&rt) {
                return rt;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "never got to: {what}\n{rt:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn files_in(&self, folder: &str) -> Vec<String> {
        fs::read_dir(self.dir.join(folder))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Plays the whole clip; returns its length and its number of audio tracks.
    fn play(&self, clip: &SavedClipInfo) -> (f32, usize) {
        let run = |codec: &[&str]| {
            let out = Command::new(&self.ffmpeg)
                .args(["-hide_banner", "-nostats", "-i", &clip.path, "-map", "0"])
                .args(codec)
                .args(["-f", "null", "-"])
                .stdin(Stdio::null())
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(out.status.success(), "{log}");
            log
        };
        // The times as they are in the file, then every image and sound decoded
        let times = run(&["-c", "copy"]);
        assert!(!times.contains("non monoton"), "{times}");
        let log = run(&[]);
        for bad in ["Error", "error", "Invalid", "corrupt"] {
            assert!(!log.contains(bad), "{log}");
        }
        assert_eq!(log.matches("Video: h264").count(), 1, "{log}");
        let length = log
            .split("Duration: ")
            .nth(1)
            .and_then(|s| s.split(',').next())
            .map(|s| {
                s.split(':')
                    .fold(0.0, |sum, part| sum * 60.0 + part.parse::<f32>().unwrap())
            })
            .unwrap();
        (length, log.matches("Audio: aac").count())
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if !thread::panicking() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn kill_ffmpeg(recorder: &ClipRecorder) -> u32 {
    let pid = recorder.active_ffmpeg_pid.load(Ordering::Acquire);
    #[cfg(windows)]
    terminate_process_by_pid(pid);
    #[cfg(not(windows))]
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    pid
}

#[test]
fn replay_waits_for_a_game_then_saves_from_memory() {
    let Some(rig) = Rig::new("memory", |_, _| {}) else {
        return;
    };
    let rt = rig.wait_until("waiting for a game", |rt| rt.waiting_for_game);
    assert!(!rt.running && !rt.can_save);
    let answer = rig.recorder.save_replay().unwrap_err();
    assert!(answer.starts_with("Waiting for a game"), "{answer}");
    let answer = rig.recorder.add_bookmark(None).unwrap_err();
    assert!(answer.starts_with("Waiting for a game"), "{answer}");

    rig.open_game(7, "Valorant");
    let rt = rig.wait_until("running", |rt| rt.running);
    let started = Instant::now();
    assert_eq!(rt.active_game, "Valorant");
    assert_eq!(rt.active_game_exe, "Valorant.exe");
    assert!(!rt.waiting_for_game);
    rig.wait_until("5 s held", |rt| rt.buffered_seconds >= 5.0);
    assert!(rig.recorder.runtime_state().can_save);
    assert_eq!(rig.files_in("clips"), Vec::<String>::new());
    assert!(!rig.dir.join("clips_buffer").exists());

    let pressed = started.elapsed().as_secs_f32();
    let clip = rig.recorder.save_replay().unwrap();
    let (length, audio_tracks) = rig.play(&clip);
    assert_eq!(audio_tracks, 3);
    // FFmpeg's own start-up is counted here too
    let missing = pressed - length;
    println!("clip of {length:.2} s, {missing:.2} s after start-up and end together");
    assert!(missing < 1.5, "{missing} s missing");
    assert_eq!(clip.game_name, "Valorant");
    assert!(clip.name.starts_with("Valorant_"), "{}", clip.name);
    assert!((clip.duration_sec - length).abs() < 0.3);
    assert!(!rig.dir.join("clips_buffer").exists());
    assert!(!rig.files_in("clips").iter().any(|f| f.contains("tmp")));
}

#[test]
fn replay_survives_alt_tab_and_an_ffmpeg_restart() {
    let Some(rig) = Rig::new("restart", |_, _| {}) else {
        return;
    };
    rig.open_game(7, "Valorant");
    rig.wait_until("3 s held", |rt| rt.buffered_seconds >= 3.0);
    rig.desktop.lock().front = None;
    rig.recorder.add_bookmark(Some("Ace".into())).unwrap();
    let killed = kill_ffmpeg(&rig.recorder);
    rig.wait_until("restarted", |rt| {
        rt.running && rig.recorder.active_ffmpeg_pid.load(Ordering::Acquire) != killed
    });
    // It worked until then, so this is not an error to show
    assert_eq!(rig.recorder.runtime_state().last_error, "");
    let restarted = Instant::now();
    rig.wait_until("2 s more", |rt| rt.buffered_seconds >= 5.0);

    let since_restart = restarted.elapsed().as_secs_f32();
    let clip = rig.recorder.save_replay().unwrap();
    let (length, _) = rig.play(&clip);
    assert!(
        length > since_restart + 1.0,
        "{length} s, restarted {since_restart} s ago"
    );
    assert_eq!(clip.game_name, "Valorant");
    // The moment marked is still where it was, whatever the restart took
    let at = clip.bookmarks[0].time_sec;
    assert!((2.5..=4.0).contains(&at), "bookmark at {at} s of {length}");
}

#[test]
fn replay_films_the_screen_the_game_is_on() {
    let Some(rig) = Rig::new("screen", |_, _| {}) else {
        return;
    };
    let width = |clip: &SavedClipInfo| {
        let out = Command::new(&rig.ffmpeg)
            .args(["-hide_banner", "-i", &clip.path])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&out.stderr).into_owned();
        ["320x180", "480x180"]
            .into_iter()
            .find(|size| log.contains(size))
            .unwrap_or_else(|| panic!("{log}"))
    };
    rig.desktop.lock().monitor = 2;
    rig.open_game(7, "Valorant");
    rig.wait_until("2 s held", |rt| rt.buffered_seconds >= 2.0);
    assert_eq!(width(&rig.recorder.save_replay().unwrap()), "480x180");

    // Moved to the other screen, then left there while the first one is used
    let before = rig.recorder.active_ffmpeg_pid.load(Ordering::Acquire);
    rig.desktop.lock().monitor = 1;
    rig.wait_until("filming the other screen", |rt| {
        let pid = rig.recorder.active_ffmpeg_pid.load(Ordering::Acquire);
        rt.running && pid != 0 && pid != before
    });
    let held = rig.recorder.runtime_state().buffered_seconds;
    assert!(held >= 2.0, "the first screen's part is lost: {held} s");
    {
        let mut desktop = rig.desktop.lock();
        desktop.front = None;
        desktop.monitor = 2;
    }
    let moved = rig.recorder.active_ffmpeg_pid.load(Ordering::Acquire);
    rig.wait_until("2 s more", |rt| rt.buffered_seconds >= held + 2.0);
    assert_eq!(width(&rig.recorder.save_replay().unwrap()), "320x180");
    let now = rig.recorder.active_ffmpeg_pid.load(Ordering::Acquire);
    assert_eq!(now, moved, "restarted for nothing");
    assert_eq!(rig.recorder.runtime_state().last_error, "");
}

#[test]
fn a_popup_says_when_a_game_starts_being_recorded() {
    let Some(rig) = Rig::new("popup", |cfg, _| cfg.buffer_seconds = 60) else {
        return;
    };
    let popups = || rig.desktop.lock().popups.clone();
    rig.wait_until("waiting for a game", |rt| rt.waiting_for_game);
    assert!(popups().is_empty());

    rig.open_game(7, "Valorant");
    rig.wait_until("said", |_| !popups().is_empty());
    assert!(rig.recorder.runtime_state().can_save, "said too early");
    let said = |name: &str| {
        (
            format!("Enregistrement · {name}"),
            "Ctrl+G pour garder la dernière minute".to_string(),
        )
    };
    assert_eq!(popups(), [said("Valorant")]);

    // Alt+Tab, an FFmpeg restart and another screen are the same recording
    rig.desktop.lock().front = None;
    let killed = kill_ffmpeg(&rig.recorder);
    rig.wait_until("restarted", |rt| {
        let pid = rig.recorder.active_ffmpeg_pid.load(Ordering::Acquire);
        rt.running && pid != 0 && pid != killed
    });
    rig.desktop.lock().monitor = 2;
    rig.open_game(7, "Valorant");
    thread::sleep(Duration::from_secs(1));
    assert_eq!(popups().len(), 1);

    // Played again later
    rig.close_game(7);
    rig.wait_until("closed", |rt| rt.waiting_for_game);
    rig.open_game(8, "Valorant");
    rig.wait_until("said again", |_| popups().len() == 2);

    // Turned off
    let quiet = ClipsConfig {
        show_ready_overlay: false,
        ..rig.cfg.clone()
    };
    rig.recorder.update_config(&quiet, None, None, false);
    rig.close_game(8);
    rig.wait_until("closed", |rt| rt.waiting_for_game);
    rig.open_game(9, "Minecraft");
    rig.wait_until("ready", |rt| rt.can_save && rt.running);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(popups().len(), 2);
}

#[test]
fn last_clip_can_be_saved_after_the_game_closes_then_memory_is_freed() {
    let Some(rig) = Rig::new("closed", |_, _| {}) else {
        return;
    };
    let shortcuts = rig.recorder.hotkey_gate();
    assert!(!shortcuts.is_active(), "taken with no game open");
    rig.open_game(7, "Valorant");
    rig.wait_until("2 s held", |rt| rt.buffered_seconds >= 2.0);
    assert!(shortcuts.is_active());
    rig.recorder.add_bookmark(Some("Ace".into())).unwrap();
    thread::sleep(Duration::from_secs(1));
    rig.close_game(7);
    let rt = rig.wait_until("closed", |rt| rt.waiting_for_game);
    assert!(!rt.running && rt.can_save);
    assert_eq!(rt.closed_game, "Valorant");
    assert!(matches!(rt.closed_seconds_left, Some(3..=4)), "{rt:?}");
    assert_eq!(rt.active_game, "");
    assert_eq!(rt.bookmark_count, 1);

    thread::sleep(Duration::from_secs(1));
    assert!(shortcuts.is_active(), "the last clip can still be saved");
    let clip = rig.recorder.save_replay().unwrap();
    let (length, _) = rig.play(&clip);
    assert_eq!(clip.game_name, "Valorant");
    let after_mark = length - clip.bookmarks[0].time_sec;
    assert!(
        (0.7..=1.7).contains(&after_mark),
        "marked {after_mark} s before the end"
    );

    let rt = rig.wait_until("freed", |rt| !rt.can_save);
    assert_eq!(rt.closed_seconds_left, None);
    assert_eq!(rt.closed_game, "");
    rig.wait_until("memory freed", |_| rig.recorder.buffer.lock().bytes() == 0);
    assert!(!shortcuts.is_active(), "kept for nothing");
    let answer = rig.recorder.save_replay().unwrap_err();
    assert!(answer.starts_with("Waiting for a game"), "{answer}");
}

#[test]
fn a_new_game_starts_empty_and_not_a_game_stops_at_once() {
    let Some(rig) = Rig::new("next", |_, _| {}) else {
        return;
    };
    rig.open_game(7, "Valorant");
    rig.wait_until("3 s held", |rt| rt.buffered_seconds >= 3.0);
    rig.close_game(7);
    rig.wait_until("closed", |rt| rt.waiting_for_game);
    rig.open_game(8, "Player");
    let rt = rig.wait_until("next one ready", |rt| rt.can_save && rt.running);
    assert!(rt.buffered_seconds < 2.0, "{rt:?}");

    let mut cfg = rig.cfg.clone();
    cfg.mark_not_game("Player.exe");
    rig.recorder.update_config(&cfg, None, None, true);
    let rt = rig.wait_until("dropped", |rt| rt.waiting_for_game);
    assert!(!rt.running && !rt.can_save, "{rt:?}");
    assert_eq!(rt.closed_game, "");
    assert_eq!(rig.recorder.buffer.lock().bytes(), 0);
    assert!(!rig.recorder.hotkey_gate().is_active());
}

#[test]
fn two_quick_saves_give_two_clips() {
    let Some(rig) = Rig::new("twice", |_, _| {}) else {
        return;
    };
    rig.open_game(7, "Valorant");
    // As early as it gets, too
    rig.wait_until("something held", |rt| rt.can_save);
    let pid = rig.recorder.active_ffmpeg_pid.load(Ordering::Acquire);
    let (a, b) = thread::scope(|s| {
        let a = s.spawn(|| rig.recorder.save_replay().unwrap());
        let b = s.spawn(|| rig.recorder.save_replay().unwrap());
        (a.join().unwrap(), b.join().unwrap())
    });
    assert_ne!(a.path, b.path);
    rig.play(&a);
    rig.play(&b);
    assert!(rig.recorder.runtime_state().running);
    assert_eq!(rig.recorder.active_ffmpeg_pid.load(Ordering::Acquire), pid);
}

#[test]
fn a_change_of_picture_size_saves_every_part() {
    let Some(rig) = Rig::new("parts", |_, _| {}) else {
        return;
    };
    rig.open_game(7, "Valorant");
    rig.wait_until("2 s held", |rt| rt.buffered_seconds >= 2.0);
    rig.recorder.add_bookmark(Some("Ace".into())).unwrap();
    rig.close_game(7);
    rig.wait_until("closed", |rt| rt.waiting_for_game);

    // What FFmpeg sends when it restarts on a screen of another size
    let other: &[u8] = include_bytes!("../../tests/fixtures/replay_12s.mp4");
    for item in FragmentParser::default().push(other).unwrap() {
        rig.recorder.buffer.lock().push(item).unwrap();
    }
    // Placed 2 s before the screen changed, which is now 12 s ago
    rig.recorder.shared.lock().bookmarks[0].0 -= Duration::from_secs(14);

    let newest = rig.recorder.save_replay().unwrap();
    let mut saved = rig.files_in("clips");
    saved.retain(|f| f.ends_with(".mp4"));
    assert_eq!(saved.len(), 2, "{saved:?}");
    assert!((rig.play(&newest).0 - 12.0).abs() < 0.2);
    assert!(newest.bookmarks.is_empty(), "{:?}", newest.bookmarks);
    let first = saved
        .iter()
        .map(|f| rig.dir.join("clips").join(f).to_string_lossy().into_owned())
        .find(|path| *path != newest.path)
        .unwrap();
    let first = SavedClipInfo {
        path: first,
        ..newest.clone()
    };
    let (length, _) = rig.play(&first);
    assert!((2.0..4.0).contains(&length), "{length}");
    let sidecar = crate::clips_nle::load_clip_sidecar(&first.path);
    assert_eq!(sidecar.game_name, "Valorant");
    assert_eq!(sidecar.bookmarks.len(), 1);
}

#[test]
fn disk_mode_works_and_cleans_up() {
    let Some(rig) = Rig::new("disk", |cfg, dir| {
        cfg.replay_storage = ReplayStorage::Disk;
        cfg.separate_audio_tracks = false;
        // Left by an older version
        for old in ["clips_buffer", "clips_snapshots/snap_1"] {
            fs::create_dir_all(dir.join(old)).unwrap();
            fs::write(dir.join(old).join("seg_00001.ts"), b"old").unwrap();
        }
    }) else {
        return;
    };
    rig.wait_until("waiting for a game", |rt| rt.waiting_for_game);
    assert_eq!(rig.files_in("clips_buffer"), Vec::<String>::new());
    assert!(!rig.dir.join("clips_snapshots").exists());

    rig.open_game(7, "Valorant");
    rig.wait_until("3 s held", |rt| rt.buffered_seconds >= 3.0);
    assert!(!rig.files_in("clips_buffer").is_empty());
    let clip = rig.recorder.save_replay().unwrap();
    let (length, audio_tracks) = rig.play(&clip);
    assert!(length >= 2.8, "{length}");
    assert_eq!(audio_tracks, 1);

    rig.close_game(7);
    rig.wait_until("closed", |rt| rt.waiting_for_game);
    assert!(!rig.files_in("clips_buffer").is_empty());
    rig.wait_until("files deleted", |_| rig.files_in("clips_buffer").is_empty());

    // Quitting while a game is open deletes them too
    rig.open_game(9, "Minecraft");
    rig.wait_until("files again", |_| !rig.files_in("clips_buffer").is_empty());
    rig.recorder.signal_stop();
    rig.wait_until("stopped", |rt| !rt.running);
    assert_eq!(rig.files_in("clips_buffer"), Vec::<String>::new());
}

#[test]
fn disk_refused_stops_with_a_message() {
    let Some(rig) = Rig::new("refused", |cfg, dir| {
        cfg.replay_storage = ReplayStorage::Disk;
        fs::write(dir.join("clips_buffer"), b"in the way").unwrap();
    }) else {
        return;
    };
    rig.open_game(7, "Valorant");
    let rt = rig.wait_until("error shown", |rt| !rt.running && !rt.last_error.is_empty());
    assert!(rt.last_error.contains("clips_buffer"), "{}", rt.last_error);
    assert!(!rt.can_save && !rt.waiting_for_game);
    // It neither tries again and again, nor moves to memory
    for _ in 0..15 {
        let rt = rig.recorder.runtime_state();
        assert!(!rt.running && !rt.can_save, "{rt:?}");
        assert!(!rt.last_error.is_empty());
        thread::sleep(Duration::from_millis(100));
    }
    assert!(rig
        .recorder
        .save_replay()
        .unwrap_err()
        .contains("clips_buffer"));

    // Turned off, the message goes away; turned on again it is still refused
    let off = ClipsConfig {
        enabled: false,
        ..rig.cfg.clone()
    };
    rig.recorder.update_config(&off, None, None, false);
    rig.wait_until("message gone", |rt| rt.last_error.is_empty());
    rig.recorder.update_config(&rig.cfg, None, None, false);
    rig.wait_until("refused again", |rt| {
        !rt.running && !rt.last_error.is_empty()
    });

    // The next game is a new chance
    fs::remove_file(rig.dir.join("clips_buffer")).unwrap();
    rig.close_game(7);
    rig.wait_until("closed", |rt| rt.waiting_for_game);
    rig.open_game(8, "Minecraft");
    rig.wait_until("ready", |rt| rt.can_save);
}

#[test]
fn always_mode_needs_no_game() {
    let Some(rig) = Rig::new("always", |cfg, _| cfg.replay_mode = ReplayMode::Always) else {
        return;
    };
    let rt = rig.wait_until("ready", |rt| rt.can_save);
    assert!(rt.running && !rt.waiting_for_game);
    assert_eq!(rt.active_game, "");
    let clip = rig.recorder.save_replay().unwrap();
    assert!(clip.name.starts_with("JIMPEE_Clip"), "{}", clip.name);

    let off = ClipsConfig {
        enabled: false,
        ..rig.cfg.clone()
    };
    rig.recorder.update_config(&off, None, None, false);
    let rt = rig.wait_until("off", |rt| !rt.running);
    assert!(!rt.waiting_for_game);
    rig.wait_until("memory freed", |_| rig.recorder.buffer.lock().bytes() == 0);
    assert!(rig.recorder.save_replay().unwrap_err().contains("off"));
}
