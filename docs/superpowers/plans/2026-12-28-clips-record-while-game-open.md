# Instant Replay follows the game and stays in memory — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Instant Replay gets ready when a game opens, keeps the last minute in memory until the game has quit, and writes video to disk only when the shortcut is pressed (or if the person chose disk mode).

**Architecture:** FFmpeg writes one fragmented MP4 stream (all codecs) to its stdout. A reader thread cuts it into fragments and pushes them into a `ReplayBuffer` that keeps the last N seconds in memory or in small files. A pure `GameFollower` decides whether a game is open; the existing supervisor thread starts and stops FFmpeg from it. Saving pipes a snapshot of the buffer into FFmpeg (`-c copy`).

**Tech Stack:** Rust 2021, `windows` 0.58, egui 0.31, FFmpeg CLI. No new dependency.

**Spec:** `docs/superpowers/specs/2026-12-28-clips-record-while-game-open-design.md`

## Global Constraints

- In memory mode no replay video reaches the disk before a save. JIMPEE never switches between memory and disk by itself.
- UI texts in English, wording as in the spec: "Waiting for a game", "Ready", "While a game is open", "Always", "Memory", "Disk", "Not a game".
- Defaults: 60 s, `Ctrl+G`, while a game is open, memory. A saved shortcut is never changed.
- Grace values: 15 s without any window = quit; 60 s to save after the game closes; game check every 1.5 s.
- CI runs on Windows without FFmpeg: `cargo fmt --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`. Tests needing FFmpeg skip themselves when it is missing.

## Review Focus

1. FFmpeg dies and restarts mid-game (Alt+Tab out of exclusive fullscreen): the last minute from before must still be in the next clip. → Tasks 3 and 4
2. Shortcut pressed a second or two after the game opens: a short valid clip or a clear message, never a broken file. → Tasks 3 and 4
3. Disk mode with a full or refused folder: capture stops with a message; memory is not used instead. → Tasks 3 and 4
4. An encoder that sends no key image for a long time: memory stays under its cap. → Task 3
5. Shortcut pressed twice quickly: two valid clips with different names, capture not interrupted. → Task 4

## Files

- `crates/audio-core/src/model.rs` — settings, defaults, one-time move of the old length
- `crates/audio-windows/src/clips_buffer.rs` (new) — fragment parser, rolling buffer, snapshot
- `crates/audio-windows/src/clips_game_watch.rs` (new) — which game is open (pure follower + Windows probe)
- `crates/audio-windows/src/clips_overlay.rs` — true-fullscreen rule, foreground lookup returning the process id
- `crates/audio-windows/src/clips.rs` — supervisor, FFmpeg arguments, saving; the HLS code goes away
- `crates/audio-windows/src/hotkeys.rs` — clip shortcuts taken only while a clip can be saved
- `crates/jimpee-app/src/{clips_view,setup_view,main}.rs`, `diagnostics.rs`, `README.md` — what the user sees

---

### Task 1: Settings

**Files:** Modify `audio-core/src/{model,lib}.rs`, `audio-windows/src/{clips,diagnostics,hotkeys}.rs`, `jimpee-app/src/{setup_view,clips_view,main}.rs`

**Interfaces — Produces:**
- `enum ReplayMode { WhileGameOpen (default), Always }`, `enum ReplayStorage { Memory (default), Disk }` (serde, `Copy`)
- `ClipsConfig.replay_mode`, `.replay_storage`, `.not_games: Vec<String>` (lowercase exe names), `.settings_rev: u32` (field-level `#[serde(default)]`, so a missing key reads 0; `Default` gives 1). `only_record_in_game` is removed.
- `ClipsConfig::is_not_game(&self, exe: &str) -> bool`, `ClipsConfig::mark_not_game(&mut self, exe: &str)`

- [ ] **Step 1: Failing tests** in `audio-core/src/lib.rs`: `old_clip_settings_move_to_one_minute_and_keep_the_shortcut`
  - `{"enabled":true,"buffer_seconds":30,"save_hotkey":"Alt+F10","only_record_in_game":false}` inside a `JimpeeConfig`, after `sanitize()`: 60 s, `Alt+F10`, `WhileGameOpen`, `Memory`, `settings_rev == 1`
  - the same with `buffer_seconds` 15 and 120: unchanged
  - a config saved by the new version with 30 s chosen: still 30 after a round trip and `sanitize()`
  - `ClipsConfig::default()`: 60, `Ctrl+G`; `buffer_seconds: 0` sanitizes to 60
  - `mark_not_game(" Foo.EXE ")` twice stores one `foo.exe`; `is_not_game("FOO.exe")` is true; `sanitize()` lowercases, trims and dedups `not_games`
- [ ] **Step 2:** `cargo test -p audio-core` fails to compile
- [ ] **Step 3: Implement**, and move every user of the old field: `clips.rs` compares `replay_mode`; diagnostics prints `replay_mode=…, replay_storage=…`; the wizard gets a "Get Ready" row with the two choices, `Ctrl+G` as default and hint; Clips Settings gets the two selectors at the top of the first card in place of the old checkbox
- [ ] **Step 4:** `cargo test -p audio-core -p audio-windows` passes; Windows clippy is clean
- [ ] **Step 5: Commit**

### Task 2: Which game is open

**Files:** Create `clips_game_watch.rs`; modify `clips_overlay.rs`, `lib.rs`

**Interfaces — Produces:**
- `enum GameProcessState { Running, NoWindow, Exited }`
- `struct DetectedGame { pid: u32, info: ActiveGameInfo }`
- `trait GameProbe: Send { fn foreground_game(&mut self, cfg: &ClipsConfig) -> Option<DetectedGame>; fn state(&mut self, pid: u32) -> GameProcessState; fn forget(&mut self, pid: u32); }`
- `GameFollower::poll(&mut self, now: Instant, probe: &mut dyn GameProbe, cfg: &ClipsConfig) -> Option<ActiveGameInfo>` (the game last in front) and `GameFollower::clear(&mut self, probe)`
- `SystemGameProbe` (Windows; finds nothing elsewhere)
- `covers_whole_monitor(win, monitor, maximized_with_frame: bool) -> bool` replaces `rect_covers_monitor_fullscreen`

- [ ] **Step 1: Failing tests** with a scripted probe:
  - `game_stays_followed_while_another_window_is_in_front` (10 min of polls with nothing in front → still followed)
  - `game_is_dropped_as_soon_as_its_process_ends`
  - `game_without_any_window_is_dropped_after_15_seconds` (14 s kept, window back resets the count, 15 s dropped)
  - `two_games_use_the_last_one_in_front_until_both_close`
  - `launcher_closing_hands_over_to_the_real_game`
  - `not_a_game_is_ignored_and_dropped_at_once`
  - `maximised_window_with_a_visible_taskbar_is_not_fullscreen`: `(-8,-8,1928,1040)` on 1920×1080 and `(-8,-8,2568,1400)` on 2560×1440 false; `(0,0,1920,1080)` and `(8,8,1912,1072)` true; full cover but `maximized_with_frame` false
- [ ] **Step 2:** run, they fail
- [ ] **Step 3: Implement.** Fullscreen = every edge within 8 px of the monitor's and not a maximised framed window (`IsZoomed` + `WS_CAPTION`). The Windows probe opens the process with `PROCESS_QUERY_LIMITED_INFORMATION` (the right already used) and keeps the handle, so the id cannot be reused; alive = `GetExitCodeProcess == 259`; window = any visible top-level window of that process (`EnumWindows`), minimised included
- [ ] **Step 4:** tests pass on Linux and under Windows; plus a Windows-only test that the probe reports a real child process `Running`/`NoWindow`, then `Exited` after it ends
- [ ] **Step 5: Commit**

### Task 3: The rolling buffer

**Files:** Create `clips_buffer.rs`, `crates/audio-windows/tests/fixtures/replay_12s.mp4` (small real FFmpeg fragmented stream, 160×90, 2 s key images, three audio tracks)

**Interfaces — Produces:**
- `FragmentParser::push(&mut self, bytes: &[u8]) -> Result<Vec<StreamItem>, String>`; `enum StreamItem { Init(Vec<u8>), Fragment(Fragment) }`; `Fragment { start_sec: f64, keyframe: bool, bytes: Vec<u8> }`
- `ReplayBuffer::new(storage: ReplayStorage, dir: PathBuf, keep_seconds: u32, max_bytes: u64) -> Self`; `push(&mut self, StreamItem) -> Result<(), String>`; `buffered_seconds() -> f32`; `bytes() -> u64`; `last_push() -> Option<Instant>`; `snapshot() -> Result<Option<ReplaySnapshot>, String>`; `clear()`; `Drop` clears
- `ReplaySnapshot::duration_sec() -> f32`, `write_to(&mut self, &mut dyn Write) -> io::Result<()>`

Rules: fragments are grouped from one key image to the next; whole groups leave when the next one already covers `keep_seconds`, or while over `max_bytes`. A single group over `max_bytes` is dropped and the buffer waits for the next key image. A second `Init` with identical bytes continues the same timeline (each `tfdt` is shifted by the end of what is already held); a different `Init` empties the buffer. A box larger than 64 MB is an error.

- [ ] **Step 1: Failing tests**
  - `parser_gives_the_same_items_whatever_the_read_size` (1 byte, 7 bytes, 64 KB, all at once)
  - `parser_refuses_a_corrupt_stream`
  - `buffer_keeps_the_last_seconds_and_starts_on_a_key_image` (keep 4 s of the 12 s fixture → 4 to 6 s, first piece is a key image) in both storages
  - `memory_mode_never_touches_the_disk` (the folder is not even created)
  - `disk_mode_deletes_what_leaves_and_everything_on_clear`
  - `disk_mode_reports_a_refused_folder` (path is a file → `Err`)
  - `memory_stays_capped_without_key_images`
  - `same_stream_restarting_keeps_what_was_there` (fixture pushed twice, keep 20 s → about 20 to 22 s, times increasing) and `different_stream_starts_empty`
  - `snapshot_is_not_disturbed_by_later_pushes` in both storages
- [ ] **Step 2:** run, they fail
- [ ] **Step 3: Implement**
- [ ] **Step 4:** tests pass
- [ ] **Step 5: Commit**

### Task 4: The recorder uses both

**Files:** Modify `clips.rs`, `lib.rs`

**Interfaces — Consumes:** Tasks 2 and 3. **Produces:**
- `ClipsRuntimeState`: `paused_no_game` becomes `waiting_for_game: bool`; new `active_game_exe: String`, `closed_game: String`, `closed_seconds_left: Option<u32>`, `can_save: bool`
- `replay_estimate(cfg: &ClipsConfig) -> ReplayEstimate { memory_mb: u32, disk_gb_per_hour: f32 }`
- `build_replay_ffmpeg_args(enc, mode, cfg, mon_w, mon_h)` ending in `-f mp4 -movflags +frag_keyframe+empty_moov+default_base_moof -frag_duration 200000 -flush_packets 1 pipe:1`; `build_save_replay_ffmpeg_args(separate_tracks, out)` reading `-f mp4 -i pipe:0`
- `ClipRecorder::with_parts(cfg, desktop, mic, RecorderParts)` for tests: `RecorderParts { probe: Box<dyn GameProbe>, test_source: Option<String>, buffer_dir: PathBuf, poll: Duration, save_after_close: Duration }`

Rules: FFmpeg ending by itself keeps the buffer and the game's name, and the next start continues it; a settings change, turning replay off, "Not a game", or a new game after the last one closed starts empty. `can_save` = capturing, or the last capture ended under 60 s ago. Clip and bookmark times count from the end of capture when it has ended. A buffer error stops capture and is shown; FFmpeg's output is closed so it can never block. Both old folders are emptied when the recorder starts.

- [ ] **Step 1: Failing tests** (real FFmpeg on a test picture, `cpu` encoder; skipped without FFmpeg)
  - `replay_waits_for_a_game_then_saves_from_memory`: nothing runs and `save_replay` answers "Waiting for a game…"; game appears → running; save → valid MP4 with the right tracks and the game's name; no file anywhere but the clip; end of the clip under 0.6 s from the press
  - `replay_survives_alt_tab_and_an_ffmpeg_restart` (kill FFmpeg; the next clip is longer than the time since the restart)
  - `last_clip_can_be_saved_after_the_game_closes_then_memory_is_freed`
  - `two_quick_saves_give_two_clips`, `disk_mode_works_and_cleans_up`, `disk_refused_stops_with_a_message`
  - argument tests updated; `replay_estimate`: Balanced 60 s → 109 MB, 4.7 GB/h
- [ ] **Step 2:** run, they fail
- [ ] **Step 3: Implement**; delete the HLS parser, playlist builder, snapshot folder and their tests
- [ ] **Step 4:** all `audio-windows` tests pass on Linux and Windows
- [ ] **Step 5: Commit**

### Task 5: Shortcuts only when useful

**Files:** Modify `hotkeys.rs`, `clips.rs`, `lib.rs`, `main.rs`

**Interfaces — Produces:** `ClipHotkeyGate` (`Default`, shared in an `Arc`): `set_active(&self, bool)`, `is_active()`, `taken() -> Vec<String>` (shortcuts Windows refused). `GlobalHotkeyManager::start(…, gate: Arc<ClipHotkeyGate>, on_action)`; `ClipRecorder::new(cfg, desktop, mic, gate)` keeps the gate equal to `can_save`, from its own thread, so it works from the tray.

- [ ] **Step 1: Failing tests:** `clip_shortcuts_follow_the_gate` (pure: which bindings are wanted when on/off, mixer and soundboard ones unaffected); Windows-only `gate_registers_and_releases_the_real_shortcut` (another registration of the same keys fails while on, works after off; `taken()` lists it when it was already owned); recorder test: gate on when a game is open, off when the save time has passed
- [ ] **Step 2:** run, they fail
- [ ] **Step 3: Implement** with a thread message to the shortcut thread
- [ ] **Step 4:** tests pass
- [ ] **Step 5: Commit**

### Task 6: What the user sees

**Files:** Modify `clips_view.rs`, `main.rs`, `setup_view.rs`, `README.md`

**Interfaces — Produces:** `replay_status(cfg: &ClipsConfig, rt: &ClipsRuntimeState) -> (String, ReplayTone)`; `ClipsEvent::NotAGame(String)`, `ClipsEvent::AllowGame(String)`

- [ ] **Step 1: Failing tests** `replay_status_says_what_the_spec_shows`: "Waiting for a game"; "Ready · Valorant · last 23 s in memory"; "Ready · last 60 s on disk"; "Valorant closed · last clip can be saved for 42 s"; "Replay Off". `clips_page_lays_out_in_every_state` renders gallery and settings at 1024 and 620 px wide
- [ ] **Step 2:** run, they fail
- [ ] **Step 3: Implement:** header status, "Not a game" beside the game's name, Save enabled on `can_save`, a line when a shortcut is taken, memory/disk amounts beside the storage choice, the "not games" list with ×, help texts, README; repaint about once a second while waiting or counting down
- [ ] **Step 4:** tests pass; look at the pages
- [ ] **Step 5: Commit**

### Task 7: Whole check

- [ ] `cargo fmt --check`, Windows clippy with `-D warnings`, all tests on Linux and Windows
- [ ] Recorder tests with the Windows FFmpeg build JIMPEE installs
- [ ] Read the full diff against the spec; push
- [ ] List what only a real Windows PC with a game can confirm
