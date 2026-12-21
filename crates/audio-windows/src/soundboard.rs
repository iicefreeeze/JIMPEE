use crate::com::ComGuard;
use audio_core::{SoundClip, SoundboardConfig};
use audio_ipc::MappedSoundboardIpc;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

const TARGET_SAMPLE_RATE: u32 = 48_000;
const BLOCK_FRAMES: usize = 480; // 10 ms @ 48 kHz
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;

#[derive(Debug, Clone, Default)]
pub struct SoundboardRuntimeState {
    /// Map of currently playing clip_id -> normalized playback progress (0.0..=1.0)
    pub playing_progress: HashMap<String, f32>,
    /// True when the active `jimpee_apo.dll` inside `audiodg.exe` has confirmed Soundboard IPC support.
    pub apo_soundboard_ready: bool,
    pub last_error: String,
}

struct PlayingVoice {
    clip_id: String,
    samples: Arc<Vec<f32>>,
    cursor: usize,
    clip_volume: f32,
}

struct SharedState {
    voices: Vec<PlayingVoice>,
    cache: HashMap<String, Arc<Vec<f32>>>,
    mic_volume: f32,
    monitor_volume: f32,
    monitor_enabled: bool,
    overlap_sounds: bool,
    normalize_volume: bool,
    monitor_device_id: Option<String>,
    last_error: String,
    clear_ipc_requested: bool,
}

pub struct SoundboardPlayer {
    state: Arc<Mutex<SharedState>>,
    sb_ipc: Option<Arc<MappedSoundboardIpc>>,
    stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SoundboardPlayer {
    pub fn start(initial_cfg: &SoundboardConfig, monitor_device_id: Option<String>) -> Self {
        let sb_ipc = MappedSoundboardIpc::open_or_create().map(Arc::new);
        let state = Arc::new(Mutex::new(SharedState {
            voices: Vec::new(),
            cache: HashMap::new(),
            mic_volume: initial_cfg.mic_volume,
            monitor_volume: initial_cfg.monitor_volume,
            monitor_enabled: initial_cfg.monitor_enabled,
            overlap_sounds: initial_cfg.overlap_sounds,
            normalize_volume: initial_cfg.normalize_volume,
            monitor_device_id,
            last_error: String::new(),
            clear_ipc_requested: false,
        }));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let st_bg = state.clone();
        let ipc_bg = sb_ipc.clone();
        let stop_bg = stop_flag.clone();

        let handle = thread::Builder::new()
            .name("jimpee-soundboard".into())
            .spawn(move || {
                run_soundboard_loop(st_bg, ipc_bg, stop_bg);
            })
            .ok();

        Self {
            state,
            sb_ipc,
            stop_flag,
            handle,
        }
    }

    pub fn update_settings(&self, cfg: &SoundboardConfig, monitor_device_id: Option<String>) {
        let mut st = self.state.lock();
        st.mic_volume = cfg.mic_volume.clamp(0.0, 1.5);
        st.monitor_volume = cfg.monitor_volume.clamp(0.0, 1.0);
        st.monitor_enabled = cfg.monitor_enabled;
        st.overlap_sounds = cfg.overlap_sounds;
        if st.normalize_volume != cfg.normalize_volume {
            st.normalize_volume = cfg.normalize_volume;
            st.cache.clear();
        }
        st.monitor_device_id = monitor_device_id;
    }

    /// Triggers a soundboard clip on a background decode task (never blocks the UI thread).
    pub fn play_clip(&self, clip: SoundClip) {
        let state_arc = self.state.clone();
        let ipc_arc = self.sb_ipc.clone();

        // Fast path if already cached in RAM
        let (cached, normalize) = {
            let st = state_arc.lock();
            (st.cache.get(&clip.path).cloned(), st.normalize_volume)
        };
        if let Some(samples) = cached {
            enqueue_voice(&state_arc, &ipc_arc, clip, samples);
            return;
        }

        // Decode off the UI thread so large MP3/FLAC/WAV files never stall rendering
        let _ = thread::Builder::new()
            .name("jimpee-sb-decode".into())
            .spawn(move || match decode_audio_to_48k_mono(&clip.path) {
                Ok(mut pcm) => {
                    if normalize {
                        normalize_clip_loudness(&mut pcm);
                    }
                    let samples = Arc::new(pcm);
                    {
                        let mut st = state_arc.lock();
                        st.cache.insert(clip.path.clone(), samples.clone());
                        st.last_error.clear();
                    }
                    enqueue_voice(&state_arc, &ipc_arc, clip, samples);
                }
                Err(e) => {
                    log::warn!("Soundboard decode failed for {}: {e}", clip.path);
                    state_arc.lock().last_error = format!("Could not decode '{}': {e}", clip.name);
                }
            });
    }

    pub fn stop_all(&self) {
        {
            let mut st = self.state.lock();
            st.voices.clear();
            st.clear_ipc_requested = true;
        }
        if let Some(ipc) = &self.sb_ipc {
            ipc.clear();
        }
    }

    pub fn evict_cached_path(&self, path: &str) {
        self.state.lock().cache.remove(path);
    }

    pub fn runtime_state(&self) -> SoundboardRuntimeState {
        let st = self.state.lock();
        let mut playing_progress = HashMap::new();
        for v in &st.voices {
            let len = v.samples.len().max(1) as f32;
            let p = (v.cursor as f32 / len).clamp(0.0, 1.0);
            playing_progress.insert(v.clip_id.clone(), p);
        }
        let apo_soundboard_ready = self
            .sb_ipc
            .as_ref()
            .is_some_and(|ipc| ipc.is_apo_soundboard_ready());
        SoundboardRuntimeState {
            playing_progress,
            apo_soundboard_ready,
            last_error: st.last_error.clone(),
        }
    }

    pub fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(ipc) = &self.sb_ipc {
            ipc.clear();
        }
    }
}

impl Drop for SoundboardPlayer {
    fn drop(&mut self) {
        self.signal_stop();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn enqueue_voice(
    state_arc: &Arc<Mutex<SharedState>>,
    ipc_arc: &Option<Arc<MappedSoundboardIpc>>,
    clip: SoundClip,
    samples: Arc<Vec<f32>>,
) {
    let mut st = state_arc.lock();
    if !st.overlap_sounds {
        st.voices.clear();
        if let Some(ipc) = ipc_arc {
            ipc.clear();
        }
    }
    st.voices.push(PlayingVoice {
        clip_id: clip.id,
        samples,
        cursor: 0,
        clip_volume: clip.volume.clamp(0.0, 1.5),
    });
}

/// Decodes any supported audio file (WAV, MP3, OGG Vorbis, FLAC, AAC/M4A) into mono 48 kHz `f32`.
pub fn decode_audio_to_48k_mono(path: &str) -> Result<Vec<f32>, String> {
    let file = File::open(path).map_err(|e| format!("File open failed: {e}"))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = Path::new(path).extension().and_then(|s| s.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| format!("Unsupported audio format: {e}"))?;

    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| "No playable audio track found.".to_string())?;
    let track_id = track.id;
    let src_sr = track.codec_params.sample_rate.unwrap_or(TARGET_SAMPLE_RATE);

    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("Codec initialization failed: {e}"))?;

    let mut mono_src: Vec<f32> = Vec::new();
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(SymphError::ResetRequired) => break,
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphError::DecodeError(_)) => continue,
            Err(_) => break,
        };

        let spec = *decoded.spec();
        let ch = spec.channels.count().max(1);
        let cap = decoded.capacity() as u64;
        if sample_buf.as_ref().is_none_or(|b| b.capacity() < cap as usize) {
            sample_buf = Some(SampleBuffer::<f32>::new(cap, spec));
        }
        if let Some(buf) = &mut sample_buf {
            buf.copy_interleaved_ref(decoded);
            let samples = buf.samples();
            if ch == 1 {
                mono_src.extend_from_slice(samples);
            } else {
                let inv_ch = 1.0 / ch as f32;
                for frame in samples.chunks_exact(ch) {
                    let sum: f32 = frame.iter().copied().sum();
                    mono_src.push((sum * inv_ch).clamp(-1.0, 1.0));
                }
            }
        }
    }

    if mono_src.is_empty() {
        return Err("Audio file contained no samples.".into());
    }

    if src_sr == TARGET_SAMPLE_RATE {
        return Ok(mono_src);
    }

    Ok(resample_linear(&mono_src, src_sr, TARGET_SAMPLE_RATE))
}

/// Normalizes a decoded mono clip to a consistent target loudness (-14 dBFS active RMS)
/// with peak protection (-1.0 dBFS ceiling) so downloaded MP3s and clips play at balanced volume
/// without ear-blasting spikes or digital clipping.
pub fn normalize_clip_loudness(samples: &mut [f32]) {
    if samples.is_empty() {
        return;
    }

    // Measure active RMS across 10 ms blocks (ignore near-silence < -50 dBFS so silent intros/outros don't skew gain)
    let mut active_sum_sq = 0.0_f64;
    let mut active_count = 0usize;
    let mut overall_sum_sq = 0.0_f64;
    let mut peak = 0.0_f32;

    for chunk in samples.chunks(BLOCK_FRAMES) {
        let mut c_sq = 0.0_f64;
        for &s in chunk {
            let a = s.abs();
            if a > peak {
                peak = a;
            }
            let sq = (s as f64) * (s as f64);
            c_sq += sq;
            overall_sum_sq += sq;
        }
        let block_rms = (c_sq / chunk.len() as f64).sqrt();
        if block_rms > 0.00316 {
            // > -50 dBFS
            active_sum_sq += c_sq;
            active_count += chunk.len();
        }
    }

    if peak < 1e-5 {
        return; // pure silence
    }

    let rms = if active_count > 0 {
        (active_sum_sq / active_count as f64).sqrt() as f32
    } else {
        (overall_sum_sq / samples.len() as f64).sqrt() as f32
    };
    if rms < 1e-5 {
        return;
    }

    // Target -14 dBFS RMS (~0.1995), clamped to [-24 dB, +18 dB] gain range
    const TARGET_RMS: f32 = 0.1995;
    const MAX_CEILING: f32 = 0.891; // -1.0 dBFS
    let mut gain = (TARGET_RMS / rms).clamp(0.063, 7.943);

    // Prevent harsh clipping if peaks would overshoot -1 dBFS significantly
    if peak * gain > 1.25 {
        gain = (1.25 / peak).min(gain);
    }

    for s in samples.iter_mut() {
        let x = *s * gain;
        // Transparent soft-knee limiter above 0.80 so peaks smoothly stay below -1.0 dBFS
        let a = x.abs();
        *s = if a <= 0.80 {
            x
        } else {
            let excess = a - 0.80;
            let limited = 0.80 + (MAX_CEILING - 0.80) * (excess / (MAX_CEILING - 0.80)).tanh();
            x.signum() * limited
        };
    }
}

fn resample_linear(src: &[f32], src_sr: u32, dst_sr: u32) -> Vec<f32> {
    if src.is_empty() || src_sr == 0 || dst_sr == 0 {
        return Vec::new();
    }
    let ratio = src_sr as f64 / dst_sr as f64;
    let out_len = ((src.len() as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    let max_idx = src.len() - 1;
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = (pos as usize).min(max_idx);
        let next = (idx + 1).min(max_idx);
        let frac = (pos - idx as f64) as f32;
        out.push(src[idx] * (1.0 - frac) + src[next] * frac);
    }
    out
}

#[cfg(windows)]
struct LocalMonitorOut {
    device_id: Option<String>,
    client: windows::Win32::Media::Audio::IAudioClient,
    render: windows::Win32::Media::Audio::IAudioRenderClient,
    buf_frames: u32,
}

#[cfg(windows)]
impl LocalMonitorOut {
    fn open(device_id: Option<&str>) -> Option<Self> {
        use windows::core::PCWSTR;
        use windows::Win32::Media::Audio::{
            eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
            MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
        };
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let device = if let Some(id) = device_id {
                let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
                enumerator
                    .GetDevice(PCWSTR(wide.as_ptr()))
                    .or_else(|_| enumerator.GetDefaultAudioEndpoint(eRender, eConsole))
                    .ok()?
            } else {
                enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?
            };

            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).ok()?;
            let channels = 2u16;
            let bits = 32u16;
            let block_align = channels * (bits / 8);
            let fmt = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
                nChannels: channels,
                nSamplesPerSec: TARGET_SAMPLE_RATE,
                nAvgBytesPerSec: TARGET_SAMPLE_RATE * block_align as u32,
                nBlockAlign: block_align,
                wBitsPerSample: bits,
                cbSize: 0,
            };
            let flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    400_000, // 40 ms buffer for glitch-free local monitoring
                    0,
                    &fmt,
                    None,
                )
                .ok()?;
            let buf_frames = client.GetBufferSize().ok()?;
            let render: IAudioRenderClient = client.GetService().ok()?;
            client.Start().ok()?;
            Some(Self {
                device_id: device_id.map(String::from),
                client,
                render,
                buf_frames,
            })
        }
    }

    fn write_mono_to_stereo(&self, mono: &[f32], gain: f32) {
        unsafe {
            let padding = self.client.GetCurrentPadding().unwrap_or(0);
            let avail = self.buf_frames.saturating_sub(padding) as usize;
            let n = mono.len().min(avail);
            if n == 0 {
                return;
            }
            if let Ok(dst_ptr) = self.render.GetBuffer(n as u32) {
                let dst = std::slice::from_raw_parts_mut(dst_ptr as *mut f32, n * 2);
                for (i, &s) in mono[..n].iter().enumerate() {
                    let v = (s * gain).clamp(-1.0, 1.0);
                    dst[i * 2] = v;
                    dst[i * 2 + 1] = v;
                }
                let _ = self.render.ReleaseBuffer(n as u32, 0);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for LocalMonitorOut {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

fn run_soundboard_loop(
    state: Arc<Mutex<SharedState>>,
    sb_ipc: Option<Arc<MappedSoundboardIpc>>,
    stop: Arc<AtomicBool>,
) {
    let _com = ComGuard::init_mta();
    let mut raw_mix = [0.0_f32; BLOCK_FRAMES];
    let mut mic_buf = [0.0_f32; BLOCK_FRAMES];

    #[cfg(windows)]
    let mut monitor_out: Option<LocalMonitorOut> = None;
    let mut idle_ticks = 0u32;
    let mut next_tick: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        let target_tick = match next_tick {
            Some(t) => t,
            None => now,
        };
        if now < target_tick {
            let rem = target_tick - now;
            thread::sleep(rem.min(Duration::from_millis(5)));
            continue;
        }

        let mut produced_any = false;
        let mut cursor_tick = target_tick;

        // Drift-free accumulator: catch up to 4x10ms blocks per wakeup so Windows' 15.6ms timer tick never slows down or stutters audio
        for _ in 0..4 {
            if cursor_tick > now {
                break;
            }

            let (has_audio, mic_gain, mon_enabled, mon_gain, mon_dev_id, was_cleared) = {
                let mut st = state.lock();
                let cleared = st.clear_ipc_requested;
                st.clear_ipc_requested = false;

                if st.voices.is_empty() {
                    (
                        false,
                        st.mic_volume,
                        st.monitor_enabled,
                        st.monitor_volume,
                        st.monitor_device_id.clone(),
                        cleared,
                    )
                } else {
                    raw_mix.fill(0.0);
                    for v in &mut st.voices {
                        let rem = v.samples.len().saturating_sub(v.cursor);
                        let n = rem.min(BLOCK_FRAMES);
                        for i in 0..n {
                            raw_mix[i] += v.samples[v.cursor + i] * v.clip_volume;
                        }
                        v.cursor += n;
                    }
                    st.voices.retain(|v| v.cursor < v.samples.len());
                    (
                        true,
                        st.mic_volume,
                        st.monitor_enabled,
                        st.monitor_volume,
                        st.monitor_device_id.clone(),
                        cleared,
                    )
                }
            };

            if was_cleared {
                #[cfg(windows)]
                {
                    monitor_out = None;
                }
            }

            if !has_audio {
                break;
            }

            produced_any = true;
            idle_ticks = 0;
            cursor_tick += Duration::from_millis(10);

            // 1. Push POST-AI-NC / POST-GATE audio straight into jimpee_apo.dll (Discord/OBS/Games)
            if let Some(ipc) = &sb_ipc {
                for i in 0..BLOCK_FRAMES {
                    mic_buf[i] = (raw_mix[i] * mic_gain).clamp(-1.0, 1.0);
                }
                ipc.push_samples(&mic_buf);
            }

            // 2. Optional local headphone monitor so user hears the soundboard clip live
            #[cfg(windows)]
            if mon_enabled && mon_gain > 0.001 {
                let need_reopen = match &monitor_out {
                    Some(m) => m.device_id != mon_dev_id,
                    None => true,
                };
                if need_reopen {
                    monitor_out = LocalMonitorOut::open(mon_dev_id.as_deref());
                }
                if let Some(m) = &monitor_out {
                    m.write_mono_to_stereo(&raw_mix, mon_gain);
                }
            } else {
                monitor_out = None;
            }
            #[cfg(not(windows))]
            let _ = (mon_enabled, mon_gain, mon_dev_id);
        }

        if !produced_any {
            next_tick = None;
            idle_ticks = idle_ticks.saturating_add(1);
            // Release WASAPI monitor device cleanly after ~0.5s idle so we hold 0 audio handles at rest
            if idle_ticks > 25 {
                #[cfg(windows)]
                {
                    monitor_out = None;
                }
            }
            thread::sleep(Duration::from_millis(20));
        } else {
            next_tick = Some(if cursor_tick + Duration::from_millis(50) < now {
                now + Duration::from_millis(10)
            } else {
                cursor_tick
            });
            thread::sleep(Duration::from_millis(4));
        }
    }
}

/// Opens a native Windows Explorer multi-file picker for Soundboard audio clips.
pub fn pick_sound_files() -> Vec<String> {
    #[cfg(not(windows))]
    {
        Vec::new()
    }

    #[cfg(windows)]
    {
        use windows::core::{PCWSTR, PWSTR};
        use windows::Win32::UI::Controls::Dialogs::{
            GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST,
            OFN_NOCHANGEDIR, OPENFILENAMEW,
        };

        let filter: Vec<u16> =
            "Audio Files (*.mp3;*.wav;*.ogg;*.flac;*.m4a)\0*.mp3;*.wav;*.ogg;*.flac;*.m4a\0All Files (*.*)\0*.*\0\0"
                .encode_utf16()
                .collect();
        let title: Vec<u16> = "Add Soundboard Audio Clips\0".encode_utf16().collect();
        let mut buf = vec![0u16; 32_768];

        let mut ofn = OPENFILENAMEW {
            lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
            lpstrFilter: PCWSTR(filter.as_ptr()),
            lpstrFile: PWSTR(buf.as_mut_ptr()),
            nMaxFile: buf.len() as u32,
            lpstrTitle: PCWSTR(title.as_ptr()),
            Flags: OFN_ALLOWMULTISELECT | OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR,
            ..Default::default()
        };

        unsafe {
            if !GetOpenFileNameW(&mut ofn).as_bool() {
                return Vec::new();
            }
        }

        // Parse double-null-terminated multi-select buffer:
        // Either single file: "C:\dir\file.mp3\0\0"
        // Or multi file:      "C:\dir\0file1.mp3\0file2.wav\0\0"
        let parts: Vec<String> = buf
            .split(|&c| c == 0)
            .take_while(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .collect();

        if parts.is_empty() {
            Vec::new()
        } else if parts.len() == 1 {
            parts
        } else {
            let dir = Path::new(&parts[0]);
            parts[1..]
                .iter()
                .map(|name| dir.join(name).to_string_lossy().to_string())
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soundboard_normalize_balances_quiet_and_loud_clips_without_clipping() {
        // 0.5s quiet 440 Hz sine (amplitude 0.05) vs loud 440 Hz sine (amplitude 0.95)
        let mut quiet: Vec<f32> = (0..24_000)
            .map(|i| 0.05 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin())
            .collect();
        let mut loud: Vec<f32> = (0..24_000)
            .map(|i| 0.95 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin())
            .collect();

        normalize_clip_loudness(&mut quiet);
        normalize_clip_loudness(&mut loud);

        let rms = |buf: &[f32]| -> f32 {
            (buf.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>() / buf.len() as f64).sqrt()
                as f32
        };
        let peak = |buf: &[f32]| -> f32 { buf.iter().fold(0.0_f32, |a, &x| a.max(x.abs())) };

        let q_rms = rms(&quiet);
        let l_rms = rms(&loud);
        assert!(
            (q_rms - 0.1995).abs() < 0.03,
            "Expected quiet clip normalized near -14 dBFS (~0.20), got {q_rms}"
        );
        assert!(
            (l_rms - 0.1995).abs() < 0.03,
            "Expected loud clip normalized near -14 dBFS (~0.20), got {l_rms}"
        );
        assert!(peak(&quiet) <= 0.90 && peak(&loud) <= 0.90);
    }
}
