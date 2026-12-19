# JIMPEE Zero-Cable Direct Mic APO & Audio Driver Layer

JIMPEE supports **zero-cable native Windows 11 microphone DSP** out of the box — no extra virtual audio devices required:

1. **Direct Mic APO (`jimpee_apo.dll` + `install_mic_apo.ps1`):** Attaches a native Rust COM-aggregatable System Effects APO directly onto your physical microphone (e.g., Focusrite USB Audio) inside Windows' `audiodg.exe`. Discord, OBS, and games automatically receive JIMPEE's RNNoise AI Noise Cancellation, Noise Gate, 10-Band EQ, De-Esser, Compressor, and Limiter directly on your real mic.
2. **Auto-Probing Mode Detection:** `install_mic_apo.ps1` automatically probes Windows 11 APO attachment modes (`LFX`, `SFX`, `MFX`, `EFX`, `CompositeSFX`), verifies live `APOProcess` heartbeats via `C:\ProgramData\JIMPEE\mic_dsp_ipc.bin`, and locks onto the winning mode.
3. **Clean One-Click Uninstall (`uninstall_mic_apo.ps1`):** Restores your microphone's original `FxProperties` backup cleanly from `C:\ProgramData\JIMPEE\apo_backup.json`.
4. **Optional Virtual Audio Drivers (`install_virtual_drivers.ps1`):** For users who also want separate virtual playback endpoints (`Game`, `Chat`, `Media`, `Aux`, `Stream`), JIMPEE auto-detects existing virtual endpoints or installs signed VB-Audio Virtual Cable on demand.
