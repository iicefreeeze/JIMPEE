use crate::com::ComGuard;
use crate::devices::{
    auto_map_virtual_endpoints, default_physical_capture_device, default_physical_render_device,
    list_audio_devices,
};
use audio_core::{
    compute_chatmix_gains, effective_channel_gain, ChannelId, JimpeeConfig, MeterSnapshot,
};
use audio_dsp::{
    ChannelDspChain, MicDspChain, MicTelemetry, DEFAULT_SAMPLE_RATE, RNNOISE_FRAME_SIZE,
};
use audio_ipc::MappedMicIpc;
use parking_lot::{Mutex, RwLock};
use rtrb::{Consumer, Producer, RingBuffer};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(windows)]
use windows::{
    core::{w, PCWSTR},
    Win32::Media::Audio::{
        IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    },
    Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL},
    Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW},
};

#[cfg(windows)]
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;

const INTERNAL_SAMPLE_RATE: u32 = DEFAULT_SAMPLE_RATE as u32; // 48,000 Hz
const BLOCK_FRAMES: usize = RNNOISE_FRAME_SIZE; // 480 frames = 10 ms @ 48 kHz
const STEREO_BLOCK_SAMPLES: usize = BLOCK_FRAMES * 2;
const RING_CAPACITY_STEREO: usize = STEREO_BLOCK_SAMPLES * 12; // 120 ms safety headroom
const RING_CAPACITY_MONO: usize = BLOCK_FRAMES * 12;

/// Lock-free atomic metering shared between audio DSP thread and UI poller.
struct SharedMeters {
    peaks: HashMap<ChannelId, AtomicU32>,
    mic_telemetry: Mutex<MicTelemetry>,
    mic_waveform: Mutex<[f32; 32]>,
    chat_vad: AtomicU32,
    chat_waveform: Mutex<[f32; 32]>,
    active_virtual_channels: RwLock<Vec<ChannelId>>,
    running: AtomicBool,
}

impl SharedMeters {
    fn new() -> Self {
        let mut peaks = HashMap::new();
        for ch in ChannelId::ALL {
            peaks.insert(ch, AtomicU32::new(0));
        }
        Self {
            peaks,
            mic_telemetry: Mutex::new(MicTelemetry::default()),
            mic_waveform: Mutex::new([0.0; 32]),
            chat_vad: AtomicU32::new(0),
            chat_waveform: Mutex::new([0.0; 32]),
            active_virtual_channels: RwLock::new(Vec::new()),
            running: AtomicBool::new(false),
        }
    }

    fn set_peak(&self, ch: ChannelId, val: f32) {
        if let Some(atom) = self.peaks.get(&ch) {
            let prev = f32::from_bits(atom.load(Ordering::Relaxed));
            let smoothed = if val > prev {
                val
            } else {
                prev * 0.85 + val * 0.15
            };
            atom.store(smoothed.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        }
    }

    fn snapshot(&self) -> MeterSnapshot {
        let mut peaks = HashMap::new();
        for ch in ChannelId::ALL {
            let v = self
                .peaks
                .get(&ch)
                .map(|a| f32::from_bits(a.load(Ordering::Relaxed)))
                .unwrap_or(0.0);
            peaks.insert(ch, v);
        }
        MeterSnapshot {
            peaks,
            mic_telemetry: *self.mic_telemetry.lock(),
            mic_waveform: self.mic_waveform.lock().to_vec(),
            chat_vad_probability: f32::from_bits(self.chat_vad.load(Ordering::Relaxed)),
            chat_waveform: self.chat_waveform.lock().to_vec(),
            mic_apo_active: false,
            engine_running: self.running.load(Ordering::Relaxed),
            active_virtual_channels: self.active_virtual_channels.read().clone(),
        }
    }
}

/// Real-time JIMPEE Audio Routing & DSP Engine.
pub struct AudioEngine {
    config: Arc<RwLock<JimpeeConfig>>,
    meters: Arc<SharedMeters>,
    stop_flag: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    virtual_map: Arc<RwLock<HashMap<ChannelId, String>>>,
    mic_ipc: Option<MappedMicIpc>,
    last_apo_heartbeat: AtomicU64,
    last_apo_seen: Mutex<Option<Instant>>,
    apo_active_flag: Arc<AtomicBool>,
}

impl AudioEngine {
    pub fn new(initial_config: JimpeeConfig) -> Self {
        let mic_ipc = MappedMicIpc::open_or_create();
        if let Some(ipc) = &mic_ipc {
            let mic_st = initial_config
                .channels
                .get(&ChannelId::Mic)
                .cloned()
                .unwrap_or_default();
            ipc.write_mic_config(&initial_config.mic_dsp, mic_st.volume, mic_st.muted);
        }
        Self {
            config: Arc::new(RwLock::new(initial_config)),
            meters: Arc::new(SharedMeters::new()),
            stop_flag: Arc::new(AtomicBool::new(false)),
            threads: Vec::new(),
            virtual_map: Arc::new(RwLock::new(HashMap::new())),
            mic_ipc,
            last_apo_heartbeat: AtomicU64::new(0),
            last_apo_seen: Mutex::new(None),
            apo_active_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn update_config(&self, cfg: JimpeeConfig) {
        if let Some(ipc) = &self.mic_ipc {
            let mic_st = cfg.channels.get(&ChannelId::Mic).cloned().unwrap_or_default();
            ipc.write_mic_config(&cfg.mic_dsp, mic_st.volume, mic_st.muted);
        }
        *self.config.write() = cfg;
    }

    pub fn virtual_endpoint_map(&self) -> HashMap<ChannelId, String> {
        self.virtual_map.read().clone()
    }

    pub fn meter_snapshot(&self) -> MeterSnapshot {
        let mut snap = self.meters.snapshot();
        if let Some(ipc) = &self.mic_ipc {
            let apo = ipc.read_apo_telemetry();
            let prev = self.last_apo_heartbeat.swap(apo.heartbeat, Ordering::Relaxed);
            let mut seen = self.last_apo_seen.lock();
            if apo.heartbeat > prev {
                *seen = Some(Instant::now());
            }
            let live = seen.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
            self.apo_active_flag.store(live, Ordering::Relaxed);
            snap.mic_apo_active = live;
            if live {
                snap.mic_telemetry = apo.telemetry;
                snap.mic_waveform = apo.waveform;
                snap.peaks.insert(ChannelId::Mic, apo.telemetry.peak);
            }
        }
        snap
    }

    /// Starts (or restarts) the real-time WASAPI capture, DSP mixing, and render threads.
    pub fn start(&mut self) {
        self.stop();
        self.stop_flag.store(false, Ordering::Relaxed);

        let devices = list_audio_devices();
        let auto_virtual = auto_map_virtual_endpoints(&devices);

        let mut vmap = HashMap::new();
        let mut active_vch = Vec::new();
        for (ch, dev) in &auto_virtual {
            vmap.insert(*ch, dev.id.clone());
            active_vch.push(*ch);
        }
        *self.virtual_map.write() = vmap.clone();
        *self.meters.active_virtual_channels.write() = active_vch;

        let cfg_snapshot = self.config.read().clone();

        // Determine physical output (Personal) and physical Mic input
        let personal_out_id = cfg_snapshot
            .channels
            .get(&ChannelId::Master)
            .and_then(|c| c.device_id.clone())
            .or_else(|| default_physical_render_device(&devices).map(|d| d.id));

        let stream_out_id = cfg_snapshot.streamer_mode.stream_device_id.clone();

        let mic_in_id = cfg_snapshot
            .channels
            .get(&ChannelId::Mic)
            .and_then(|c| c.device_id.clone())
            .or_else(|| default_physical_capture_device(&devices).map(|d| d.id));

        let processed_mic_out_id = vmap.get(&ChannelId::Mic).cloned();

        // Ring buffers: per-virtual-playback-channel capture -> DSP mixer
        let mut playback_consumers: Vec<(ChannelId, Consumer<f32>)> = Vec::new();

        for ch in ChannelId::PLAYBACK_CHANNELS {
            if let Some(virt_dev_id) = vmap.get(&ch).cloned() {
                // Prevent feedback loop: never loopback-capture the exact same device we render to
                if personal_out_id.as_deref() == Some(virt_dev_id.as_str()) {
                    continue;
                }
                let (prod, cons) = RingBuffer::<f32>::new(RING_CAPACITY_STEREO);
                playback_consumers.push((ch, cons));

                let stop = self.stop_flag.clone();
                let name = format!("jimpee-cap-{}", ch.label().to_lowercase());
                if let Ok(h) = thread::Builder::new().name(name).spawn(move || {
                    run_wasapi_capture_loop(&virt_dev_id, true, 2, prod, stop);
                }) {
                    self.threads.push(h);
                }
            }
        }

        // Physical Mic capture -> DSP mixer
        let mic_consumer = if let Some(mic_id) = mic_in_id {
            let (prod, cons) = RingBuffer::<f32>::new(RING_CAPACITY_MONO);
            let stop = self.stop_flag.clone();
            if let Ok(h) = thread::Builder::new()
                .name("jimpee-cap-mic".into())
                .spawn(move || {
                    run_wasapi_capture_loop(&mic_id, false, 1, prod, stop);
                })
            {
                self.threads.push(h);
            }
            Some(cons)
        } else {
            None
        };

        // Render output ring buffers (only spawn personal output when virtual playback or sidetone is active)
        let personal_prod = if let Some(out_id) = personal_out_id {
            let (prod, cons) = RingBuffer::<f32>::new(RING_CAPACITY_STEREO);
            let stop = self.stop_flag.clone();
            if let Ok(h) = thread::Builder::new()
                .name("jimpee-out-personal".into())
                .spawn(move || {
                    run_wasapi_render_loop(&out_id, 2, cons, stop);
                })
            {
                self.threads.push(h);
            }
            Some(prod)
        } else {
            None
        };

        let stream_prod = if let Some(out_id) = stream_out_id {
            let (prod, cons) = RingBuffer::<f32>::new(RING_CAPACITY_STEREO);
            let stop = self.stop_flag.clone();
            if let Ok(h) = thread::Builder::new()
                .name("jimpee-out-stream".into())
                .spawn(move || {
                    run_wasapi_render_loop(&out_id, 2, cons, stop);
                })
            {
                self.threads.push(h);
            }
            Some(prod)
        } else {
            None
        };

        let mic_out_prod = if let Some(out_id) = processed_mic_out_id {
            let (prod, cons) = RingBuffer::<f32>::new(RING_CAPACITY_STEREO);
            let stop = self.stop_flag.clone();
            if let Ok(h) = thread::Builder::new()
                .name("jimpee-out-mic".into())
                .spawn(move || {
                    run_wasapi_render_loop(&out_id, 2, cons, stop);
                })
            {
                self.threads.push(h);
            }
            Some(prod)
        } else {
            None
        };

        // Main DSP & Mixing Thread
        let cfg_arc = self.config.clone();
        let meters = self.meters.clone();
        let stop = self.stop_flag.clone();
        let apo_active = self.apo_active_flag.clone();
        meters.running.store(true, Ordering::Relaxed);

        if let Ok(h) = thread::Builder::new()
            .name("jimpee-dsp-mixer".into())
            .spawn(move || {
                run_dsp_mixer_loop(
                    cfg_arc,
                    meters,
                    playback_consumers,
                    mic_consumer,
                    personal_prod,
                    stream_prod,
                    mic_out_prod,
                    stop,
                    apo_active,
                );
            })
        {
            self.threads.push(h);
        }
    }

    /// Signals all audio threads to stop without blocking the caller.
    pub fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        self.meters.running.store(false, Ordering::Relaxed);
    }

    pub fn stop(&mut self) {
        self.signal_stop();
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_dsp_mixer_loop(
    config: Arc<RwLock<JimpeeConfig>>,
    meters: Arc<SharedMeters>,
    mut playback_inputs: Vec<(ChannelId, Consumer<f32>)>,
    mut mic_input: Option<Consumer<f32>>,
    mut personal_out: Option<Producer<f32>>,
    mut stream_out: Option<Producer<f32>>,
    mut mic_out: Option<Producer<f32>>,
    stop: Arc<AtomicBool>,
    apo_active: Arc<AtomicBool>,
) {
    #[cfg(windows)]
    let mmcss = unsafe {
        let mut idx = 0u32;
        AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut idx).ok()
    };

    let mut ch_chains: HashMap<ChannelId, ChannelDspChain> = HashMap::new();
    for ch in ChannelId::PLAYBACK_CHANNELS {
        ch_chains.insert(ch, ChannelDspChain::new(DEFAULT_SAMPLE_RATE));
    }
    let mut mic_chain = MicDspChain::new(DEFAULT_SAMPLE_RATE);

    let mut personal_mix = vec![0.0_f32; STEREO_BLOCK_SAMPLES];
    let mut stream_mix = vec![0.0_f32; STEREO_BLOCK_SAMPLES];
    let mut ch_buf = vec![0.0_f32; STEREO_BLOCK_SAMPLES];
    let mut mic_buf = vec![0.0_f32; BLOCK_FRAMES];
    let mut mic_stereo_buf = vec![0.0_f32; STEREO_BLOCK_SAMPLES];

    let mut tick_counter = 0u32;

    while !stop.load(Ordering::Relaxed) {
        let start = std::time::Instant::now();
        personal_mix.fill(0.0);
        stream_mix.fill(0.0);

        // Read latest config snapshot cleanly
        let cfg = config.read().clone();

        // Refresh DSP parameters periodically (every 2 blocks = 20ms) to keep CPU negligible
        if tick_counter % 2 == 0 {
            for ch in ChannelId::PLAYBACK_CHANNELS {
                if let (Some(chain), Some(dsp_cfg)) =
                    (ch_chains.get_mut(&ch), cfg.channel_dsp.get(&ch))
                {
                    chain.update_config(dsp_cfg);
                }
            }
            mic_chain.update_config(&cfg.mic_dsp);
        }
        tick_counter = tick_counter.wrapping_add(1);

        let master = cfg.channels.get(&ChannelId::Master).cloned().unwrap_or_default();
        let (cm_game, cm_chat) = compute_chatmix_gains(cfg.chatmix);

        // 1. Process virtual playback channels -> Personal & Stream mixes
        let mut any_playback_audio = false;
        for (ch, consumer) in &mut playback_inputs {
            let avail = consumer.slots();
            if avail < STEREO_BLOCK_SAMPLES {
                meters.set_peak(*ch, 0.0);
                continue;
            }
            // Keep latency tight: drop excess backlog if buffer drifts > 4 blocks
            if avail > STEREO_BLOCK_SAMPLES * 4 {
                let to_drop = avail - STEREO_BLOCK_SAMPLES * 2;
                if let Ok(chunk) = consumer.read_chunk(to_drop) {
                    chunk.commit_all();
                }
            }
            if let Ok(chunk) = consumer.read_chunk(STEREO_BLOCK_SAMPLES) {
                let (s1, s2) = chunk.as_slices();
                ch_buf[..s1.len()].copy_from_slice(s1);
                ch_buf[s1.len()..STEREO_BLOCK_SAMPLES].copy_from_slice(s2);
                chunk.commit_all();
            }

            if let Some(chain) = ch_chains.get_mut(ch) {
                let peak = chain.process_interleaved_stereo(&mut ch_buf);
                if *ch == ChannelId::Chat {
                    meters
                        .chat_vad
                        .store(chain.last_vad().to_bits(), Ordering::Relaxed);
                    let mut wave = meters.chat_waveform.lock();
                    let stride = BLOCK_FRAMES / 32;
                    for (i, slot) in wave.iter_mut().enumerate() {
                        let f_idx = (i * stride).min(BLOCK_FRAMES - 1);
                        let mono = 0.5 * (ch_buf[f_idx * 2] + ch_buf[f_idx * 2 + 1]);
                        *slot = *slot * 0.45 + mono * 0.55;
                    }
                }
                let ch_state = cfg.channels.get(ch).cloned().unwrap_or_default();
                let cm = match ch {
                    ChannelId::Game => cm_game,
                    ChannelId::Chat => cm_chat,
                    _ => 1.0,
                };
                let personal_gain = effective_channel_gain(
                    master.volume,
                    master.muted,
                    ch_state.volume,
                    ch_state.muted,
                    cm,
                );
                meters.set_peak(*ch, peak * personal_gain);

                if personal_gain > 0.0 {
                    any_playback_audio = true;
                    for i in 0..STEREO_BLOCK_SAMPLES {
                        personal_mix[i] += ch_buf[i] * personal_gain;
                    }
                }

                if cfg.streamer_mode.enabled {
                    let stream_gain = if ch_state.stream_muted || master.stream_muted {
                        0.0
                    } else {
                        ch_state.stream_volume * master.stream_volume
                    };
                    if stream_gain > 0.0 {
                        for i in 0..STEREO_BLOCK_SAMPLES {
                            stream_mix[i] += ch_buf[i] * stream_gain;
                        }
                    }
                }
            }
        }

        // 2. Process Physical Microphone -> AI Noise Cancel + Gate + EQ + De-Esser + Comp + Limiter
        // Skip duplicate RNNoise processing when Direct Mic APO is already live in audiodg.exe
        // and neither Sidetone, Streamer Mode, nor Virtual Mic output needs a local copy.
        let mut mic_has_audio = false;
        let skip_local_mic_dsp = apo_active.load(Ordering::Relaxed)
            && !cfg.mic_dsp.sidetone_enabled
            && !cfg.streamer_mode.enabled
            && mic_out.is_none();
        if let Some(mic_cons) = &mut mic_input {
            let avail = mic_cons.slots();
            if skip_local_mic_dsp {
                if avail > 0 {
                    if let Ok(chunk) = mic_cons.read_chunk(avail) {
                        chunk.commit_all();
                    }
                }
            } else if avail >= BLOCK_FRAMES {
                if avail > BLOCK_FRAMES * 4 {
                    if let Ok(chunk) = mic_cons.read_chunk(avail - BLOCK_FRAMES * 2) {
                        chunk.commit_all();
                    }
                }
                if let Ok(chunk) = mic_cons.read_chunk(BLOCK_FRAMES) {
                    let (s1, s2) = chunk.as_slices();
                    mic_buf[..s1.len()].copy_from_slice(s1);
                    mic_buf[s1.len()..BLOCK_FRAMES].copy_from_slice(s2);
                    chunk.commit_all();
                }

                let mic_state = cfg.channels.get(&ChannelId::Mic).cloned().unwrap_or_default();
                let telemetry = mic_chain.process_mono(&mut mic_buf);
                let mic_gain = if mic_state.muted { 0.0 } else { mic_state.volume };

                for s in &mut mic_buf {
                    *s = (*s * mic_gain).clamp(-1.0, 1.0);
                }

                meters.set_peak(ChannelId::Mic, telemetry.peak * mic_gain);
                *meters.mic_telemetry.lock() = telemetry;

                // Downsample 480 samples -> 32 waveform bars for live AI NC wave UI
                {
                    let mut wave = meters.mic_waveform.lock();
                    let stride = BLOCK_FRAMES / 32;
                    for (i, slot) in wave.iter_mut().enumerate() {
                        let sample = mic_buf[(i * stride).min(BLOCK_FRAMES - 1)];
                        *slot = *slot * 0.45 + sample * 0.55;
                    }
                }

                // Write processed mic to virtual mic output (Discord/OBS)
                if let Some(m_out) = &mut mic_out {
                    for i in 0..BLOCK_FRAMES {
                        mic_stereo_buf[i * 2] = mic_buf[i];
                        mic_stereo_buf[i * 2 + 1] = mic_buf[i];
                    }
                    if let Ok(mut chunk) = m_out.write_chunk(STEREO_BLOCK_SAMPLES) {
                        let (d1, d2) = chunk.as_mut_slices();
                        d1.copy_from_slice(&mic_stereo_buf[..d1.len()]);
                        d2.copy_from_slice(&mic_stereo_buf[d1.len()..STEREO_BLOCK_SAMPLES]);
                        chunk.commit_all();
                    }
                }

                // Low-latency Sidetone into Personal Mix
                if cfg.mic_dsp.sidetone_enabled && cfg.mic_dsp.sidetone_volume > 0.001 && !mic_state.muted {
                    let st = cfg.mic_dsp.sidetone_volume.clamp(0.0, 1.0);
                    mic_has_audio = true;
                    for i in 0..BLOCK_FRAMES {
                        let s = mic_buf[i] * st;
                        personal_mix[i * 2] += s;
                        personal_mix[i * 2 + 1] += s;
                    }
                }

                // Include Mic in Stream Mix when Streamer Mode is active
                if cfg.streamer_mode.enabled && !mic_state.stream_muted && !master.stream_muted {
                    let sm_gain = mic_state.stream_volume * master.stream_volume;
                    for i in 0..BLOCK_FRAMES {
                        let s = mic_buf[i] * sm_gain;
                        stream_mix[i * 2] += s;
                        stream_mix[i * 2 + 1] += s;
                    }
                }
            }
        }

        // 3. Soft-clip Master & push to Personal Output
        let mut master_peak = 0.0_f32;
        for s in &mut personal_mix {
            *s = s.clamp(-1.0, 1.0);
            master_peak = master_peak.max(s.abs());
        }
        meters.set_peak(ChannelId::Master, master_peak);

        if any_playback_audio || mic_has_audio {
            if let Some(p_out) = &mut personal_out {
                if let Ok(mut chunk) = p_out.write_chunk(STEREO_BLOCK_SAMPLES) {
                    let (d1, d2) = chunk.as_mut_slices();
                    d1.copy_from_slice(&personal_mix[..d1.len()]);
                    d2.copy_from_slice(&personal_mix[d1.len()..STEREO_BLOCK_SAMPLES]);
                    chunk.commit_all();
                }
            }
        }

        if cfg.streamer_mode.enabled {
            for s in &mut stream_mix {
                *s = s.clamp(-1.0, 1.0);
            }
            if let Some(s_out) = &mut stream_out {
                if let Ok(mut chunk) = s_out.write_chunk(STEREO_BLOCK_SAMPLES) {
                    let (d1, d2) = chunk.as_mut_slices();
                    d1.copy_from_slice(&stream_mix[..d1.len()]);
                    d2.copy_from_slice(&stream_mix[d1.len()..STEREO_BLOCK_SAMPLES]);
                    chunk.commit_all();
                }
            }
        }

        // Maintain ~10 ms pacing (480 samples @ 48 kHz)
        let elapsed = start.elapsed();
        let target = Duration::from_millis(10);
        if elapsed < target {
            thread::sleep(target - elapsed);
        }
    }

    #[cfg(windows)]
    if let Some(handle) = mmcss {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(handle);
        }
    }
}

#[cfg(windows)]
fn build_f32_format(channels: u16) -> WAVEFORMATEX {
    let bits_per_sample = 32u16;
    let block_align = channels * (bits_per_sample / 8);
    let avg_bytes_per_sec = INTERNAL_SAMPLE_RATE * block_align as u32;
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
        nChannels: channels,
        nSamplesPerSec: INTERNAL_SAMPLE_RATE,
        nAvgBytesPerSec: avg_bytes_per_sec,
        nBlockAlign: block_align,
        wBitsPerSample: bits_per_sample,
        cbSize: 0,
    }
}

#[cfg(windows)]
unsafe fn get_device_by_id(device_id: &str) -> Option<IMMDevice> {
    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
    let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
    enumerator.GetDevice(PCWSTR(wide.as_ptr())).ok()
}

fn run_wasapi_capture_loop(
    device_id: &str,
    is_loopback: bool,
    out_channels: u16,
    mut producer: Producer<f32>,
    stop: Arc<AtomicBool>,
) {
    #[cfg(not(windows))]
    {
        let _ = (device_id, is_loopback, out_channels, producer, stop);
    }

    #[cfg(windows)]
    {
        let _com = ComGuard::init_mta();
        unsafe {
            let mmcss = {
                let mut idx = 0u32;
                AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut idx).ok()
            };

            let Some(device) = get_device_by_id(device_id) else {
                log::warn!("Capture device not found: {device_id}");
                return;
            };
            let Ok(client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
                log::warn!("Failed to activate capture IAudioClient for {device_id}");
                return;
            };

            // Query device's native channel count (critical for Focusrite Analogue 1+2 stereo mics!)
            let native_channels = match client.GetMixFormat() {
                Ok(ptr) if !ptr.is_null() => {
                    let ch = (*ptr).nChannels.clamp(1, 8);
                    CoTaskMemFree(Some(ptr as *const _));
                    ch
                }
                _ => out_channels.max(1),
            };

            // Capture at the device's native channel count (48 kHz f32) and downmix in Rust so
            // Focusrite Input 1 or Input 2 is never dropped by Windows' Front-Center channel mask.
            let cap_channels = if out_channels == 1 {
                native_channels.min(2)
            } else {
                out_channels
            };

            let fmt = build_f32_format(cap_channels);
            let mut flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if is_loopback {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }

            let hns_duration = 200_000i64;
            if let Err(e) = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                hns_duration,
                0,
                &fmt as *const WAVEFORMATEX,
                None,
            ) {
                log::warn!(
                    "WASAPI capture Initialize failed ({device_id}, ch={cap_channels}, loopback={is_loopback}): {e}"
                );
                return;
            }

            log::info!(
                "WASAPI capture active: {device_id} (native_ch={native_channels}, cap_ch={cap_channels}, out_ch={out_channels}, loopback={is_loopback})"
            );

            let Ok(cap_client) = client.GetService::<IAudioCaptureClient>() else {
                return;
            };

            if client.Start().is_err() {
                return;
            }

            let mut mono_scratch: Vec<f32> = Vec::with_capacity(2048);

            while !stop.load(Ordering::Relaxed) {
                let mut packet_len = cap_client.GetNextPacketSize().unwrap_or(0);
                if packet_len == 0 {
                    thread::sleep(Duration::from_millis(4));
                    continue;
                }
                while packet_len > 0 && !stop.load(Ordering::Relaxed) {
                    let mut data_ptr = std::ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut buf_flags = 0u32;
                    if cap_client
                        .GetBuffer(&mut data_ptr, &mut num_frames, &mut buf_flags, None, None)
                        .is_err()
                    {
                        break;
                    }
                    let frames = num_frames as usize;
                    if frames > 0 && !data_ptr.is_null() {
                        let is_silent = (buf_flags & 0x2) != 0; // AUDCLNT_BUFFERFLAGS_SILENT
                        let out_sample_count = frames * (out_channels as usize);

                        if out_channels == 1 && cap_channels >= 2 {
                            mono_scratch.clear();
                            if is_silent {
                                mono_scratch.resize(frames, 0.0);
                            } else {
                                let src = std::slice::from_raw_parts(
                                    data_ptr as *const f32,
                                    frames * (cap_channels as usize),
                                );
                                // Sum L + R (clamped) so a single XLR mic on Focusrite Input 1 OR Input 2 keeps full gain
                                for frame in src.chunks_exact(cap_channels as usize) {
                                    mono_scratch.push((frame[0] + frame[1]).clamp(-1.0, 1.0));
                                }
                            }
                            if let Ok(mut chunk) = producer.write_chunk(frames) {
                                let (d1, d2) = chunk.as_mut_slices();
                                d1.copy_from_slice(&mono_scratch[..d1.len()]);
                                d2.copy_from_slice(&mono_scratch[d1.len()..frames]);
                                chunk.commit_all();
                            }
                        } else if let Ok(mut chunk) = producer.write_chunk(out_sample_count) {
                            let (d1, d2) = chunk.as_mut_slices();
                            if is_silent {
                                d1.fill(0.0);
                                d2.fill(0.0);
                            } else {
                                let src = std::slice::from_raw_parts(
                                    data_ptr as *const f32,
                                    out_sample_count,
                                );
                                d1.copy_from_slice(&src[..d1.len()]);
                                d2.copy_from_slice(&src[d1.len()..out_sample_count]);
                            }
                            chunk.commit_all();
                        }
                    }
                    let _ = cap_client.ReleaseBuffer(num_frames);
                    packet_len = cap_client.GetNextPacketSize().unwrap_or(0);
                }
            }

            let _ = client.Stop();
            if let Some(h) = mmcss {
                let _ = AvRevertMmThreadCharacteristics(h);
            }
        }
    }
}

fn run_wasapi_render_loop(
    device_id: &str,
    channels: u16,
    mut consumer: Consumer<f32>,
    stop: Arc<AtomicBool>,
) {
    #[cfg(not(windows))]
    {
        let _ = (device_id, channels, consumer, stop);
    }

    #[cfg(windows)]
    {
        let _com = ComGuard::init_mta();
        unsafe {
            let mmcss = {
                let mut idx = 0u32;
                AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut idx).ok()
            };

            let Some(device) = get_device_by_id(device_id) else {
                log::warn!("Render device not found: {device_id}");
                return;
            };
            let Ok(client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
                return;
            };

            let fmt = build_f32_format(channels);
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            let hns_duration = 200_000i64;
            if let Err(e) = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                hns_duration,
                0,
                &fmt as *const WAVEFORMATEX,
                None,
            ) {
                log::warn!("WASAPI render Initialize failed ({device_id}): {e}");
                return;
            }
            log::info!("WASAPI render active: {device_id} (ch={channels})");

            let Ok(buf_frames) = client.GetBufferSize() else {
                return;
            };
            let Ok(render_client) = client.GetService::<IAudioRenderClient>() else {
                return;
            };
            if client.Start().is_err() {
                return;
            }

            while !stop.load(Ordering::Relaxed) {
                let padding = client.GetCurrentPadding().unwrap_or(0);
                let avail_frames = buf_frames.saturating_sub(padding) as usize;
                let avail_samples_in_ring = consumer.slots();
                let frames_to_write = avail_frames.min(avail_samples_in_ring / channels as usize);

                if frames_to_write == 0 {
                    thread::sleep(Duration::from_millis(4));
                    continue;
                }

                let samples_to_write = frames_to_write * channels as usize;
                if let Ok(dst_ptr) = render_client.GetBuffer(frames_to_write as u32) {
                    let dst = std::slice::from_raw_parts_mut(
                        dst_ptr as *mut f32,
                        samples_to_write,
                    );
                    if let Ok(chunk) = consumer.read_chunk(samples_to_write) {
                        let (s1, s2) = chunk.as_slices();
                        dst[..s1.len()].copy_from_slice(s1);
                        dst[s1.len()..samples_to_write].copy_from_slice(s2);
                        chunk.commit_all();
                    } else {
                        dst.fill(0.0);
                    }
                    let _ = render_client.ReleaseBuffer(frames_to_write as u32, 0);
                }
            }

            let _ = client.Stop();
            if let Some(h) = mmcss {
                let _ = AvRevertMmThreadCharacteristics(h);
            }
        }
    }
}
