# JIMPEE

**100% Native Rust** open-source, bloat-free audio mixer and creator suite for Windows 11.
**Zero Electron. Zero WebView2. Zero JavaScript.** Built with native GPU-accelerated `egui`/`eframe`, a real-time WASAPI engine, and a native Windows 11 System Effects APO (`jimpee_apo.dll`).

## Key Features
- **Multi-Channel Virtual Mixer:** `MASTER`, `GAME`, `CHAT`, `MEDIA`, `AUX`, and `MIC` strips with per-app drag-and-drop / click WASAPI routing, Windows default output device switching (`IPolicyConfig`), independent or linked output devices, and live VU metering.
  - **Per-channel output:** Game, Chat, Media and Aux can each play on their own device (or follow Master), with or without a virtual cable. Apps are moved to their channel's output automatically and handed back to Windows when you unassign them; apps on a virtual cable are also handed back when JIMPEE quits, so nothing goes silent.
  - **New apps & hot-plug:** apps opened later take their channel's volume within a few seconds, even with JIMPEE in the tray. The device list refreshes itself, and a saved headset is used again as soon as it reconnects.
  - **Virtual cables:** volume, mute and ChatMix need no cable; EQ & effects on Game, Chat, Media and Aux do. Each cable serves one channel, chosen in **Settings → Audio Routing & Drivers**. With Direct Mic APO enabled, a single VB-Cable goes to Chat by default; otherwise it carries the processed mic.
- **Real-Time ChatMix:** Smooth Game <-> Chat balance slider directly beneath `GAME` and `CHAT` with global hotkey bindings (`Ctrl+Alt+Left` / `Ctrl+Alt+Right`).
- **Streamer Mode (Dual Mix):** Separate Personal Mix (headset) and Stream Mix (OBS/Discord) faders and mute states.
- **10-Band Parametric EQ & Playback FX:** Interactive GPU-painted frequency response graph with draggable nodes, Peak / Shelf / Pass filters, built-in gaming & broadcast presets, local JSON presets, Smart Volume (RMS AGC), Bass Boost, Voice Clarity, and Spatial Audio (HRTF binaural virtual surround).
- **Direct Mic APO (Zero-Cable Windows 11 Mic DSP):**
  - Native COM-aggregatable System Effects APO (`jimpee_apo.dll`) injected straight into Windows' `audiodg.exe` onto your physical microphone — Discord, OBS, and games receive processed mic audio with no virtual cables.
  - **AI Noise Cancellation:** Selectable **RNNoise (Fast)** (`nnnoiseless`) or **DeepFilterNet3 (Strong)** (native neural model when compiled with `audio-dsp/deepfilternet`, or high-aggression ClearCast Pro fallback by default) at 48 kHz with continuous suppression control and live waveform visualizer.
  - **Full Mic Chain:** Noise Reduction fallback, Auto-Threshold Noise Gate (Attack/Hold/Release), Compressor, De-Esser, Brickwall Limiter, 80 Hz High-Pass, and low-latency Sidetone monitoring.
- **Soundboard:** Multi-format pad playback (`WAV`, `MP3`, `OGG`, `FLAC`, `M4A` via pure-Rust `symphonia`), auto-level loudness normalization, overlap mode, global hotkeys, and **post-AI-NC direct mic injection** via `soundboard_ipc.bin` so clips stay crisp through noise cancellation and gates.
- **Clip Studio:** Import local media, record desktop loopback, or fetch YouTube audio/video (`yt-dlp`), trim with waveform preview, apply fade-in/out, gain, normalization, and speed adjustments, and export directly to Soundboard WAV, MP3, or trimmed MP4.
- **Clips (GPU Instant Replay & Video Editor):** Instant Replay gets ready when a game opens and keeps the last minute in memory until the game is closed; a video is written only when you press the shortcut (`Ctrl+G` by default). It films the screen the game is on, and a small pop-up tells you when it starts. It can also run all the time, or keep the last minute on disk. Hardware-accelerated capture (`NVENC` / `AMF` / `QSV` / `libx264` fallback), visual filmstrip clip editor, 1-click Discord `<10 MB` compression, and native Windows Shell OLE drag-and-drop directly into Discord.
- **System Tray, Zero-Idle-GPU, Auto-Updater & Diagnostics:** Closing to tray suspends GPU rendering while keeping audio & global hotkeys active; single-instance wake guard; SHA-256 verified GitHub Releases auto-updater; and a 1-click, **no-login-required** in-app Bug Report modal (powered by a lightweight [Cloudflare Worker relay](workers/bug-report/README.md)) with pre-filled sanitized diagnostics.

## Runtime Components & Optional Tools
- **Core binaries:** `jimpee.exe` + `jimpee_apo.dll` + `driver/*.ps1` (statically linked CRT on both `windows-gnu` and `windows-msvc`; no VC++ Redistributable required). See [driver/README.md](driver/README.md) for Direct Mic APO and optional VB-Audio Virtual Cable details.
- **Optional media tools (Clips & Clip Studio):** Downloaded on demand from within the app into `%LOCALAPPDATA%\JIMPEE\tools` (`ffmpeg.exe`, `ffprobe.exe`, `yt-dlp.exe`).

## Installation (Windows 11)
1. Download **`JIMPEE-Setup-v<version>.exe`** from [GitHub Releases](https://github.com/iicefreeeze/JIMPEE/releases) and run the per-user installer (no administrator rights required; English & French UI).
2. Or extract **`JIMPEE-windows-x64.zip`** completely and run **`Install-JIMPEE.cmd`**.

## Building & Packaging from Source
```powershell
# Run workspace unit tests (locked to Cargo.lock)
cargo test --workspace --locked

# Build optimized release binaries (jimpee.exe + jimpee_apo.dll)
cargo build --release --locked -p jimpee -p jimpee-apo
# Outputs: target\release\jimpee.exe and target\release\jimpee_apo.dll

# Package dist/, JIMPEE-windows-x64.zip, NSIS JIMPEE-Setup-v*.exe, and checksums.sha256
.\scripts\build_release.ps1
```
