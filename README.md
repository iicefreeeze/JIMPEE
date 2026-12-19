# JIMPEE

**100% Native Rust** open-source, bloat-free alternative to SteelSeries GG Sonar for Windows 11.
**Zero Electron. Zero WebView2. Zero JavaScript. Zero external DLLs.** Single standalone native GPU-accelerated executable.

## Key Features
- **Multi-Channel Virtual Mixer:** `MASTER`, `GAME`, `CHAT`, `MEDIA`, `AUX`, and `MIC` strips with per-app drag-and-drop / click WASAPI routing, independent or linked output devices, and live VU metering.
- **Real-Time ChatMix:** Smooth Game ↔ Chat balance slider directly beneath `GAME` and `CHAT` with global hotkey bindings (`Ctrl+Alt+Left` / `Ctrl+Alt+Right`).
- **Streamer Mode (Dual Mix):** Separate Personal Mix (headset) and Stream Mix (OBS/Discord) faders and mute states.
- **10-Band Parametric EQ:** Interactive GPU-painted frequency response graph with draggable nodes, Peak / Shelf / Pass filters, built-in gaming & broadcast presets, and local JSON presets.
- **Playback Audio FX:** Smart Volume (RMS AGC), Bass Boost, Voice Clarity, and Spatial Audio (HRTF binaural virtual surround).
- **Microphone DSP Chain:**
  - **AI Noise Cancellation** powered by local **RNNoise (`nnnoiseless`)** at 48 kHz / 10 ms frames with continuous Min–Max suppression slider and live teal waveform visualizer.
  - **Noise Reduction** fallback (Background + Impact transient suppressor, auto-disabled while AI NC is active).
  - **Noise Gate** with automatic ambient noise-floor threshold computation + Attack/Hold/Release controls.
  - **Compressor**, **De-Esser**, **Brickwall Limiter**, **80 Hz High-Pass**, and low-latency **Sidetone** monitoring.
- **Windows System Tray & Zero-Idle-GPU Mode:** Closing the window hides it to the System Tray and suspends GPU rendering while keeping the real-time WASAPI audio engine and global hotkeys running silently.

## Building & Running
```powershell
# Run all unit tests
cargo test --workspace

# Build optimized standalone native executable
cargo build --release -p jimpee
```
Run `dist/jimpee.exe` directly — zero dependencies required.
