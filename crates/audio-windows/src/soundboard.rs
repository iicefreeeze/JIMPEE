use crate::com::ComGuard;
use crate::studio::StaComGuard;
use audio_core::{SoundClip, SoundboardConfig};
use audio_ipc::{MappedSoundboardIpc, SOUNDBOARD_LEAD_SAMPLES};
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

const TARGET_SAMPLE_RATE: u32 = 48_000;
const BLOCK_FRAMES: usize = 480; // 10 ms @ 48 kHz
const BLOCK_DURATION: Duration = Duration::from_millis(10);
/// Listeners always have this much audio waiting, so a late wakeup of this thread is never heard.
const LEAD: Duration =
    Duration::from_millis((SOUNDBOARD_LEAD_SAMPLES * 1_000 / TARGET_SAMPLE_RATE as usize) as u64);
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;

const MIN_DECODE_SAMPLE_RATE: u32 = 8_000;
const MAX_DECODE_SAMPLE_RATE: u32 = 384_000;
const MAX_SOUNDBOARD_DURATION_SECS: usize = 300; // 5 minutes per soundboard clip
const MAX_STUDIO_DURATION_SECS: usize = 1_800; // 30 minutes for Studio editor
const CACHE_MAX_BYTES: usize = 128 * 1024 * 1024; // 128 MB LRU PCM cache budget
const MAX_POLYPHONY_VOICES: usize = 12;
const MAX_CONSECUTIVE_DECODE_ERRORS: usize = 64;
const MAX_STREAM_RESETS: usize = 4;

#[derive(Debug, Clone, Default)]
pub struct SoundboardRuntimeState {
    /// Map of currently playing clip_id -> normalized playback progress (0.0..=1.0)
    pub playing_progress: HashMap<String, f32>,
    /// True when the active `jimpee_apo.dll` inside `audiodg.exe` has confirmed Soundboard IPC support.
    pub apo_soundboard_ready: bool,
    pub last_error: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified_nanos: u128,
}

fn file_fingerprint(path: &str) -> Option<FileFingerprint> {
    let meta = std::fs::metadata(path).ok()?;
    let modified_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(FileFingerprint {
        len: meta.len(),
        modified_nanos,
    })
}

struct CachedClip {
    fingerprint: Option<FileFingerprint>,
    samples: Arc<Vec<f32>>,
    bytes: usize,
    last_used_seq: u64,
}

struct PlayingVoice {
    clip_id: String,
    samples: Arc<Vec<f32>>,
    cursor: usize,
    clip_volume: f32,
}

struct SharedState {
    voices: Vec<PlayingVoice>,
    cache: HashMap<String, CachedClip>,
    cache_bytes: usize,
    lru_seq: u64,
    play_gen: u64,
    norm_gen: u64,
    in_flight: HashMap<String, Vec<(SoundClip, u64)>>,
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
            cache_bytes: 0,
            lru_seq: 0,
            play_gen: 0,
            norm_gen: 0,
            in_flight: HashMap::new(),
            mic_volume: initial_cfg.mic_volume.clamp(0.0, 1.5),
            monitor_volume: initial_cfg.monitor_volume.clamp(0.0, 1.0),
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
        // Drop evicted PCM buffers outside the lock so the 10ms audio loop is never stalled.
        let dropped_cache = {
            let mut st = self.state.lock();
            st.mic_volume = cfg.mic_volume.clamp(0.0, 1.5);
            st.monitor_volume = cfg.monitor_volume.clamp(0.0, 1.0);
            st.monitor_enabled = cfg.monitor_enabled;
            st.overlap_sounds = cfg.overlap_sounds;
            st.monitor_device_id = monitor_device_id;
            if st.normalize_volume != cfg.normalize_volume {
                st.normalize_volume = cfg.normalize_volume;
                st.norm_gen = st.norm_gen.wrapping_add(1);
                st.cache_bytes = 0;
                Some(std::mem::take(&mut st.cache))
            } else {
                None
            }
        };
        drop(dropped_cache);
    }

    /// Triggers a soundboard clip on a background decode task (never blocks the UI thread).
    pub fn play_clip(&self, clip: SoundClip) {
        let state_arc = self.state.clone();
        let fp = file_fingerprint(&clip.path);

        let (stale_evicted, spawn_decode) = {
            let mut st = state_arc.lock();
            if !st.overlap_sounds {
                st.play_gen = st.play_gen.wrapping_add(1);
            }
            let trigger_gen = st.play_gen;

            // Validate cached entry against on-disk (mtime, len) for clean hot-reload
            let cache_hit = st.cache.get(&clip.path).map(|e| e.fingerprint == fp);
            let mut stale = None;
            if cache_hit == Some(true) {
                st.lru_seq = st.lru_seq.wrapping_add(1);
                let lru = st.lru_seq;
                if let Some(entry) = st.cache.get_mut(&clip.path) {
                    entry.last_used_seq = lru;
                    let samples = entry.samples.clone();
                    enqueue_voice_locked(&mut st, clip, samples);
                    return;
                }
            } else if cache_hit == Some(false) {
                if let Some(old) = st.cache.remove(&clip.path) {
                    st.cache_bytes = st.cache_bytes.saturating_sub(old.bytes);
                    stale = Some(old);
                }
            }

            // Deduplicate concurrent hotkey/click decodes for the exact same file path
            let overlap = st.overlap_sounds;
            if let Some(waiters) = st.in_flight.get_mut(&clip.path) {
                if !overlap {
                    waiters.clear();
                }
                waiters.push((clip, trigger_gen));
                (stale, None)
            } else {
                let path = clip.path.clone();
                let name = clip.name.clone();
                let normalize = st.normalize_volume;
                let norm_gen = st.norm_gen;
                st.in_flight.insert(path.clone(), vec![(clip, trigger_gen)]);
                (stale, Some((path, name, normalize, norm_gen)))
            }
        };
        drop(stale_evicted);

        let Some((path, name, normalize, my_norm_gen)) = spawn_decode else {
            return;
        };

        // Decode off the UI thread so large MP3/FLAC/WAV files never stall rendering
        let _ = thread::Builder::new()
            .name("jimpee-sb-decode".into())
            .spawn(move || {
                let decoded_fp = file_fingerprint(&path);
                let result = decode_audio_to_48k_mono_limited(&path, MAX_SOUNDBOARD_DURATION_SECS)
                    .map(|mut pcm| {
                        if normalize {
                            normalize_clip_loudness(&mut pcm);
                        }
                        Arc::new(pcm)
                    });

                let evicted: Vec<CachedClip> = {
                    let mut st = state_arc.lock();
                    let waiters = st.in_flight.remove(&path).unwrap_or_default();
                    let mut to_drop = Vec::new();

                    match result {
                        Ok(samples) => {
                            if st.norm_gen == my_norm_gen {
                                let bytes = samples.len() * std::mem::size_of::<f32>();
                                if bytes <= CACHE_MAX_BYTES {
                                    if let Some(old) = st.cache.remove(&path) {
                                        st.cache_bytes = st.cache_bytes.saturating_sub(old.bytes);
                                        to_drop.push(old);
                                    }
                                    st.lru_seq = st.lru_seq.wrapping_add(1);
                                    let lru = st.lru_seq;
                                    st.cache.insert(
                                        path.clone(),
                                        CachedClip {
                                            fingerprint: decoded_fp,
                                            samples: samples.clone(),
                                            bytes,
                                            last_used_seq: lru,
                                        },
                                    );
                                    st.cache_bytes = st.cache_bytes.saturating_add(bytes);
                                    evict_lru_over_budget(&mut st, &mut to_drop);
                                }
                            }
                            st.last_error.clear();

                            let current_gen = st.play_gen;
                            for (w_clip, w_gen) in waiters {
                                if w_gen == current_gen {
                                    enqueue_voice_locked(&mut st, w_clip, samples.clone());
                                }
                            }
                        }
                        Err(e) => {
                            log::warn!("Soundboard decode failed for {path}: {e}");
                            st.last_error = format!("Could not decode '{name}': {e}");
                        }
                    }

                    to_drop
                };
                drop(evicted);
            });
    }

    pub fn stop_all(&self) {
        let mut st = self.state.lock();
        st.voices.clear();
        st.play_gen = st.play_gen.wrapping_add(1);
        for waiters in st.in_flight.values_mut() {
            waiters.clear();
        }
        st.clear_ipc_requested = true;
    }

    pub fn evict_cached_path(&self, path: &str) {
        let evicted = {
            let mut st = self.state.lock();
            st.cache.remove(path).inspect(|old| {
                st.cache_bytes = st.cache_bytes.saturating_sub(old.bytes);
            })
        };
        drop(evicted);
    }

    pub fn runtime_state(&self) -> SoundboardRuntimeState {
        let (voice_snapshot, last_error) = {
            let st = self.state.lock();
            let vs: Vec<(String, f32)> = st
                .voices
                .iter()
                .map(|v| {
                    let len = v.samples.len().max(1) as f32;
                    let p = (v.cursor as f32 / len).clamp(0.0, 1.0);
                    (v.clip_id.clone(), p)
                })
                .collect();
            (vs, st.last_error.clone())
        };
        let mut playing_progress = HashMap::with_capacity(voice_snapshot.len());
        for (id, p) in voice_snapshot {
            playing_progress.insert(id, p);
        }
        let apo_soundboard_ready = self
            .sb_ipc
            .as_ref()
            .is_some_and(|ipc| ipc.is_apo_soundboard_ready());
        SoundboardRuntimeState {
            playing_progress,
            apo_soundboard_ready,
            last_error,
        }
    }

    pub fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        let mut st = self.state.lock();
        st.voices.clear();
        st.clear_ipc_requested = true;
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

fn evict_lru_over_budget(st: &mut SharedState, to_drop: &mut Vec<CachedClip>) {
    while st.cache_bytes > CACHE_MAX_BYTES && st.cache.len() > 1 {
        let oldest_key = st
            .cache
            .iter()
            .min_by_key(|(_, v)| v.last_used_seq)
            .map(|(k, _)| k.clone());
        let Some(key) = oldest_key else {
            break;
        };
        if let Some(old) = st.cache.remove(&key) {
            st.cache_bytes = st.cache_bytes.saturating_sub(old.bytes);
            to_drop.push(old);
        } else {
            break;
        }
    }
}

fn enqueue_voice_locked(st: &mut SharedState, clip: SoundClip, samples: Arc<Vec<f32>>) {
    if !st.overlap_sounds {
        st.voices.clear();
        st.clear_ipc_requested = true;
    } else {
        while st.voices.len() >= MAX_POLYPHONY_VOICES {
            st.voices.remove(0);
        }
    }
    let vol = if clip.volume.is_finite() {
        clip.volume.clamp(0.0, 1.5)
    } else {
        1.0
    };
    st.voices.push(PlayingVoice {
        clip_id: clip.id,
        samples,
        cursor: 0,
        clip_volume: vol,
    });
}

#[inline]
pub(crate) fn required_sample_buffer_samples(frames: usize, channels: usize) -> usize {
    frames.saturating_mul(channels.max(1))
}

#[inline]
pub(crate) fn scrub_sample(s: f32) -> f32 {
    if s.is_finite() {
        s.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Smooth C1-continuous `tanh` soft-knee bus limiter above `0.85` (ceiling `0.98`),
/// preventing harsh digital clipping during polyphonic playback or gain boost.
#[inline]
pub(crate) fn soft_limit_sample(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    const KNEE: f32 = 0.85;
    const CEIL: f32 = 0.98;
    let a = x.abs();
    if a <= KNEE {
        x
    } else {
        let headroom = CEIL - KNEE;
        let limited = KNEE + headroom * ((a - KNEE) / headroom).tanh();
        x.signum() * limited
    }
}

/// Decodes any supported audio file (WAV, MP3, OGG Vorbis, FLAC, AAC/M4A) into mono 48 kHz `f32`.
pub fn decode_audio_to_48k_mono(path: &str) -> Result<Vec<f32>, String> {
    decode_audio_to_48k_mono_limited(path, MAX_STUDIO_DURATION_SECS)
}

pub(crate) fn decode_audio_to_48k_mono_limited(
    path: &str,
    max_duration_secs: usize,
) -> Result<Vec<f32>, String> {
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

    if let Some(hdr_sr) = track.codec_params.sample_rate {
        if !(MIN_DECODE_SAMPLE_RATE..=MAX_DECODE_SAMPLE_RATE).contains(&hdr_sr) {
            return Err(format!("Unsupported audio sample rate: {hdr_sr} Hz."));
        }
    }

    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("Codec initialization failed: {e}"))?;

    let max_output_samples = max_duration_secs.saturating_mul(TARGET_SAMPLE_RATE as usize);
    let mut mono_48k: Vec<f32> = Vec::new();
    let mut mono_src: Vec<f32> = Vec::new();
    let mut current_sr: Option<u32> = None;
    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    let mut consecutive_decode_errs = 0usize;
    let mut reset_count = 0usize;

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(SymphError::ResetRequired) => {
                reset_count += 1;
                if reset_count > MAX_STREAM_RESETS {
                    return Err("Audio stream exceeded maximum reset count.".into());
                }
                decoder.reset();
                continue;
            }
            Err(SymphError::IoError(e)) => {
                return Err(format!("Audio read I/O error: {e}"));
            }
            Err(e) => {
                if mono_src.is_empty() && mono_48k.is_empty() {
                    return Err(format!("Audio demux error: {e}"));
                }
                break;
            }
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => {
                consecutive_decode_errs = 0;
                d
            }
            Err(SymphError::DecodeError(e)) => {
                consecutive_decode_errs += 1;
                if consecutive_decode_errs > MAX_CONSECUTIVE_DECODE_ERRORS {
                    return Err(format!("Corrupt audio stream: {e}"));
                }
                continue;
            }
            Err(SymphError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(format!("Audio decode error: {e}")),
        };

        let frames = decoded.frames();
        if frames == 0 {
            continue;
        }

        let spec = *decoded.spec();
        let ch = spec.channels.count().max(1);
        let pkt_sr = spec.rate;
        if !(MIN_DECODE_SAMPLE_RATE..=MAX_DECODE_SAMPLE_RATE).contains(&pkt_sr) {
            return Err(format!("Unsupported decoded sample rate: {pkt_sr} Hz."));
        }

        // Handle mid-stream sample rate changes (e.g. chained OGG or HE-AAC SBR)
        if let Some(prev_sr) = current_sr {
            if prev_sr != pkt_sr && !mono_src.is_empty() {
                flush_segment_to_48k(&mut mono_src, prev_sr, &mut mono_48k);
            }
        }
        current_sr = Some(pkt_sr);

        // Allocate SampleBuffer based on total interleaved SAMPLES (frames * channels),
        // not frame count alone, preventing Symphonia assertion panics on variable-block packets.
        let req_samples = required_sample_buffer_samples(frames, ch);
        let alloc_frames = decoded.capacity().max(frames) as u64;
        if sample_buf
            .as_ref()
            .is_none_or(|b| b.capacity() < req_samples)
        {
            sample_buf = Some(SampleBuffer::<f32>::new(alloc_frames, spec));
        }
        if let Some(buf) = &mut sample_buf {
            buf.copy_interleaved_ref(decoded);
            let samples = buf.samples();
            if ch == 1 {
                mono_src.reserve(samples.len());
                for &s in samples {
                    mono_src.push(scrub_sample(s));
                }
            } else {
                let inv_ch = 1.0 / ch as f32;
                mono_src.reserve(samples.len() / ch);
                for frame in samples.chunks_exact(ch) {
                    let mut sum = 0.0_f32;
                    for &s in frame {
                        if s.is_finite() {
                            sum += s;
                        }
                    }
                    mono_src.push((sum * inv_ch).clamp(-1.0, 1.0));
                }
            }
        }

        // Hard decoded-length cap inside loop to defeat decompression bombs / huge files
        let pending_48k =
            ((mono_src.len() as u128) * (TARGET_SAMPLE_RATE as u128)) / (pkt_sr as u128);
        if (mono_48k.len() as u128).saturating_add(pending_48k) > max_output_samples as u128 {
            return Err(format!(
                "Audio file exceeds maximum supported length ({} min).",
                (max_duration_secs / 60).max(1)
            ));
        }
    }

    if let Some(sr) = current_sr {
        if mono_48k.is_empty() {
            if mono_src.is_empty() {
                return Err("Audio file contained no samples.".into());
            }
            if sr == TARGET_SAMPLE_RATE {
                return Ok(mono_src);
            }
            let resampled = resample_linear(&mono_src, sr, TARGET_SAMPLE_RATE);
            if resampled.is_empty() {
                return Err("Audio resampling produced no samples.".into());
            }
            return Ok(resampled);
        }
        flush_segment_to_48k(&mut mono_src, sr, &mut mono_48k);
    }

    if mono_48k.is_empty() {
        return Err("Audio file contained no samples.".into());
    }
    Ok(mono_48k)
}

fn flush_segment_to_48k(mono_src: &mut Vec<f32>, src_sr: u32, mono_48k: &mut Vec<f32>) {
    if mono_src.is_empty() {
        return;
    }
    if src_sr == TARGET_SAMPLE_RATE {
        mono_48k.extend_from_slice(mono_src);
    } else {
        let resampled = resample_linear(mono_src, src_sr, TARGET_SAMPLE_RATE);
        mono_48k.extend_from_slice(&resampled);
    }
    mono_src.clear();
}

/// Normalizes a decoded mono clip to a consistent target loudness (-14 dBFS active RMS)
/// with peak protection (-1.0 dBFS ceiling) so downloaded MP3s and clips play at balanced volume
/// without ear-blasting spikes or digital clipping.
pub fn normalize_clip_loudness(samples: &mut [f32]) {
    if samples.is_empty() {
        return;
    }

    // Scrub non-finite samples up front so NaN/Inf from corrupt float WAVs can never poison RMS/APO.
    for s in samples.iter_mut() {
        if !s.is_finite() {
            *s = 0.0;
        }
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
    if !rms.is_finite() || rms < 1e-5 {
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
    if src.is_empty()
        || !(MIN_DECODE_SAMPLE_RATE..=MAX_DECODE_SAMPLE_RATE).contains(&src_sr)
        || !(MIN_DECODE_SAMPLE_RATE..=MAX_DECODE_SAMPLE_RATE).contains(&dst_sr)
    {
        return Vec::new();
    }
    let ratio = src_sr as f64 / dst_sr as f64;
    let out_len_f = ((src.len() as f64) / ratio).round().max(1.0);
    let max_allowed = (MAX_STUDIO_DURATION_SECS * TARGET_SAMPLE_RATE as usize) as f64;
    if !out_len_f.is_finite() || out_len_f > max_allowed {
        return Vec::new();
    }
    let out_len = out_len_f as usize;
    let mut out = Vec::with_capacity(out_len);
    let max_idx = src.len() - 1;
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = (pos as usize).min(max_idx);
        let next = (idx + 1).min(max_idx);
        let frac = (pos - idx as f64) as f32;
        let a = scrub_sample(src[idx]);
        let b = scrub_sample(src[next]);
        out.push(a * (1.0 - frac) + b * frac);
    }
    out
}

#[cfg(windows)]
struct LocalMonitorOut {
    device_id: Option<String>,
    client: windows::Win32::Media::Audio::IAudioClient,
    render: windows::Win32::Media::Audio::IAudioRenderClient,
    buf_frames: u32,
    residual: VecDeque<f32>,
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
                    1_000_000, // 100 ms buffer absorbs Windows 15.6 ms timer jitter cleanly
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
                residual: VecDeque::with_capacity(BLOCK_FRAMES * 8),
            })
        }
    }

    /// Queues mono samples into the residual ring and flushes into WASAPI.
    /// Returns `false` if the WASAPI endpoint was invalidated/disconnected so the caller reopens it.
    fn write_mono_to_stereo(&mut self, mono: &[f32], gain: f32) -> bool {
        const MAX_RESIDUAL: usize = BLOCK_FRAMES * 8; // 80 ms cap
        for &s in mono {
            self.residual.push_back(soft_limit_sample(s * gain));
        }
        if self.residual.len() > MAX_RESIDUAL {
            let drop_n = self.residual.len() - MAX_RESIDUAL;
            self.residual.drain(..drop_n);
        }
        self.flush_residual()
    }

    fn flush_residual(&mut self) -> bool {
        if self.residual.is_empty() {
            return true;
        }
        unsafe {
            let Ok(padding) = self.client.GetCurrentPadding() else {
                return false;
            };
            let avail = self.buf_frames.saturating_sub(padding) as usize;
            let n = self.residual.len().min(avail);
            if n == 0 {
                return true;
            }
            let Ok(dst_ptr) = self.render.GetBuffer(n as u32) else {
                return false;
            };
            let dst = std::slice::from_raw_parts_mut(dst_ptr as *mut f32, n * 2);
            for (i, v) in self.residual.drain(..n).enumerate() {
                dst[i * 2] = v;
                dst[i * 2 + 1] = v;
            }
            self.render.ReleaseBuffer(n as u32, 0).is_ok()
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

/// Paces 10 ms blocks on the clock while keeping `LEAD` of audio queued ahead of the listeners.
struct BlockPacer {
    /// When the listeners will have played everything handed out so far.
    drained_at: Instant,
}

impl BlockPacer {
    /// Time left before another block is needed; zero when one is due now.
    fn wait(&mut self, now: Instant) -> Duration {
        // They ran dry (new clip, or this thread was stalled): rebuild the whole lead from now.
        self.drained_at = self.drained_at.max(now);
        (self.drained_at + BLOCK_DURATION).saturating_duration_since(now + LEAD)
    }

    fn block_sent(&mut self) {
        self.drained_at += BLOCK_DURATION;
    }

    /// The listeners were told to drop what they had queued.
    fn restart(&mut self, now: Instant) {
        self.drained_at = now;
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
    let mut pacer = BlockPacer {
        drained_at: Instant::now(),
    };

    while !stop.load(Ordering::Relaxed) {
        let wait = pacer.wait(Instant::now());
        if !wait.is_zero() {
            thread::sleep(wait.min(Duration::from_millis(5)));
            continue;
        }

        let (has_audio, mic_gain, mon_enabled, mon_gain, mon_dev_id, was_cleared) = {
            let mut st = state.lock();
            let cleared = st.clear_ipc_requested;
            st.clear_ipc_requested = false;

            let has_audio = !st.voices.is_empty();
            if has_audio {
                raw_mix.fill(0.0);
                for v in &mut st.voices {
                    let rem = v.samples.len().saturating_sub(v.cursor);
                    let n = rem.min(BLOCK_FRAMES);
                    for (dst, &src) in raw_mix[..n]
                        .iter_mut()
                        .zip(&v.samples[v.cursor..v.cursor + n])
                    {
                        *dst += src * v.clip_volume;
                    }
                    v.cursor += n;
                }
                st.voices.retain(|v| v.cursor < v.samples.len());
            }
            (
                has_audio,
                st.mic_volume,
                st.monitor_enabled,
                st.monitor_volume,
                st.monitor_device_id.clone(),
                cleared,
            )
        };

        // Sole-producer IPC clear: prevents cross-thread races between clear() and push_samples()
        if was_cleared {
            if let Some(ipc) = &sb_ipc {
                ipc.clear();
            }
            #[cfg(windows)]
            {
                monitor_out = None;
            }
            pacer.restart(Instant::now());
        }

        if !has_audio {
            #[cfg(windows)]
            if let Some(m) = &mut monitor_out {
                if !m.flush_residual() {
                    monitor_out = None;
                }
            }
            idle_ticks = idle_ticks.saturating_add(1);
            // Release WASAPI monitor device cleanly after ~0.5s idle so we hold 0 audio handles at rest
            if idle_ticks > 25 {
                #[cfg(windows)]
                {
                    monitor_out = None;
                }
            }
            thread::sleep(Duration::from_millis(20));
            continue;
        }
        idle_ticks = 0;

        // Opening the headphones can take longer than `LEAD`: do it before the mic gets its first
        // block, otherwise the start of the clip is cut on Discord.
        #[cfg(windows)]
        if mon_enabled && mon_gain > 0.001 {
            let need_reopen = match &monitor_out {
                Some(m) => m.device_id != mon_dev_id,
                None => true,
            };
            if need_reopen {
                monitor_out = LocalMonitorOut::open(mon_dev_id.as_deref());
            }
        } else {
            monitor_out = None;
        }
        #[cfg(not(windows))]
        let _ = (mon_enabled, mon_gain, mon_dev_id);

        // 1. Push POST-AI-NC / POST-GATE audio straight into jimpee_apo.dll (Discord/OBS/Games)
        if let Some(ipc) = &sb_ipc {
            for (dst, &s) in mic_buf.iter_mut().zip(&raw_mix) {
                *dst = soft_limit_sample(s * mic_gain);
            }
            ipc.push_samples(&mic_buf);
        }

        // 2. Optional local headphone monitor so user hears the soundboard clip live
        #[cfg(windows)]
        if let Some(m) = &mut monitor_out {
            if !m.write_mono_to_stereo(&raw_mix, mon_gain) {
                monitor_out = None;
            }
        }

        pacer.block_sent();
    }

    if let Some(ipc) = &sb_ipc {
        ipc.clear();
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

        let _sta = StaComGuard::init_sta();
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

    #[test]
    fn normalize_scrubs_nan_and_inf_samples() {
        let mut buf = vec![0.1, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.2];
        normalize_clip_loudness(&mut buf);
        assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 0.90));
    }

    #[test]
    fn resample_linear_rejects_extreme_sample_rates_and_sanitizes_nan() {
        let src = vec![0.25_f32; 1000];
        // Extreme 1 Hz or 0 Hz sample rate must never allocate gigabytes
        assert!(resample_linear(&src, 0, 48_000).is_empty());
        assert!(resample_linear(&src, 1, 48_000).is_empty());
        assert!(resample_linear(&src, u32::MAX, 48_000).is_empty());

        let dirty = vec![0.0, f32::NAN, 0.5, f32::INFINITY];
        let out = resample_linear(&dirty, 24_000, 48_000);
        assert!(!out.is_empty());
        assert!(out.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    #[test]
    fn soft_limiter_stays_smooth_and_bounded() {
        assert_eq!(soft_limit_sample(0.5), 0.5);
        assert_eq!(soft_limit_sample(-0.85), -0.85);
        assert_eq!(soft_limit_sample(f32::NAN), 0.0);
        assert_eq!(soft_limit_sample(f32::INFINITY), 0.0);
        for &x in &[0.9_f32, 1.5, 4.0, 20.0, -3.5] {
            let y = soft_limit_sample(x);
            assert!(y.is_finite());
            assert!(y.abs() > 0.85 && y.abs() <= 0.981, "x={x} -> y={y}");
            assert_eq!(y.signum(), x.signum());
        }
    }

    /// Blocks handed out at `now`, like the soundboard loop does.
    fn blocks_due(pacer: &mut BlockPacer, now: Instant) -> usize {
        let mut n = 0;
        while pacer.wait(now).is_zero() {
            pacer.block_sent();
            n += 1;
        }
        n
    }

    #[test]
    fn pacer_gives_a_lead_then_follows_the_clock() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut pacer = BlockPacer { drained_at: t0 };

        assert_eq!(blocks_due(&mut pacer, ms(0)), 6);
        assert_eq!(blocks_due(&mut pacer, ms(9)), 0);
        assert_eq!(blocks_due(&mut pacer, ms(10)), 1);
        // A wakeup 35 ms late is caught up entirely: the 60 ms lead hid it.
        assert_eq!(blocks_due(&mut pacer, ms(45)), 3);
        assert_eq!(blocks_due(&mut pacer, ms(50)), 1);
        // Over one minute the pace is exactly real time.
        let total: usize = (6..=6_005)
            .map(|i| blocks_due(&mut pacer, ms(i * 10)))
            .sum();
        assert_eq!(total, 6_000);
    }

    #[test]
    fn pacer_rebuilds_only_the_lead_after_a_stall_or_a_stop() {
        let t0 = Instant::now();
        let mut pacer = BlockPacer { drained_at: t0 };
        blocks_due(&mut pacer, t0);

        // Stalled for 300 ms: the clip resumes where it was, without a burst of 30 blocks.
        let later = t0 + Duration::from_millis(300);
        assert_eq!(blocks_due(&mut pacer, later), 6);

        // "Stop" flushed the queue: the next clip gets a full lead right away.
        pacer.restart(later);
        assert_eq!(blocks_due(&mut pacer, later), 6);
    }

    #[test]
    fn sample_buffer_sizing_accounts_for_channels() {
        // Stereo packet growing from 256 frames (512 samples) to 512 frames (1024 samples)
        let prev_buf_capacity_samples = required_sample_buffer_samples(256, 2);
        let next_required_samples = required_sample_buffer_samples(512, 2);
        assert_eq!(prev_buf_capacity_samples, 512);
        assert_eq!(next_required_samples, 1024);
        assert!(prev_buf_capacity_samples < next_required_samples);
    }

    #[test]
    fn polyphony_cap_steals_oldest_voice() {
        let mut st = SharedState {
            voices: Vec::new(),
            cache: HashMap::new(),
            cache_bytes: 0,
            lru_seq: 0,
            play_gen: 0,
            norm_gen: 0,
            in_flight: HashMap::new(),
            mic_volume: 1.0,
            monitor_volume: 1.0,
            monitor_enabled: false,
            overlap_sounds: true,
            normalize_volume: true,
            monitor_device_id: None,
            last_error: String::new(),
            clear_ipc_requested: false,
        };
        let pcm = Arc::new(vec![0.1_f32; 480]);
        for i in 0..20 {
            let clip = SoundClip {
                id: format!("c{i}"),
                name: format!("Clip {i}"),
                path: format!("p{i}.wav"),
                volume: 1.0,
                hotkey: String::new(),
                color_index: 0,
            };
            enqueue_voice_locked(&mut st, clip, pcm.clone());
        }
        assert_eq!(st.voices.len(), MAX_POLYPHONY_VOICES);
        assert_eq!(st.voices.first().unwrap().clip_id, "c8");
        assert_eq!(st.voices.last().unwrap().clip_id, "c19");
    }
}
