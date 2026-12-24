use crate::com::ComGuard;
use crate::devices::{list_audio_devices, resolve_endpoints, EndpointPlan};
use crate::pacing::{BlockPacer, ElasticReader};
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
const BLOCK_PERIOD: Duration = Duration::from_millis(10);
/// How often capture and render threads check their device.
const DEVICE_POLL: Duration = Duration::from_millis(4);
/// Delay before a stream whose device stopped working is opened again.
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
/// Audio kept ahead of the mixer (capture threads deliver 10 ms packets every 4 ms poll).
const INPUT_TARGET_FRAMES: usize = BLOCK_FRAMES * 5 / 2;
/// Audio kept ahead of an output device, including what the device already holds.
const OUTPUT_TARGET_FRAMES: usize = BLOCK_FRAMES * 2;
/// Silence sent after the last sound (500 ms) so short pauses do not stop the output stream.
const OUTPUT_TAIL_BLOCKS: u32 = 50;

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
    plan: EndpointPlan,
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
            plan: EndpointPlan::default(),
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
        self.plan.virtual_endpoints.clone()
    }

    /// Devices the running engine was started with.
    pub fn endpoint_plan(&self) -> &EndpointPlan {
        &self.plan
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
        let plan = resolve_endpoints(&self.config.read(), &devices);
        self.plan = plan.clone();
        *self.meters.active_virtual_channels.write() =
            plan.virtual_endpoints.keys().copied().collect();

        let EndpointPlan {
            virtual_endpoints: vmap,
            personal_out: personal_out_id,
            stream_out: stream_out_id,
            mic_in: mic_in_id,
        } = plan;
        let processed_mic_out_id = vmap.get(&ChannelId::Mic).cloned();

        // Ring buffers: per-virtual-playback-channel capture -> DSP mixer
        let mut playback_consumers: Vec<(ChannelId, ElasticReader)> = Vec::new();

        for ch in ChannelId::PLAYBACK_CHANNELS {
            if let Some(virt_dev_id) = vmap.get(&ch).cloned() {
                // Prevent feedback loop: never loopback-capture the exact same device we render to
                if personal_out_id.as_deref() == Some(virt_dev_id.as_str()) {
                    continue;
                }
                let (prod, cons) = RingBuffer::<f32>::new(RING_CAPACITY_STEREO);
                playback_consumers.push((ch, input_reader(cons, 2)));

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
            Some(input_reader(cons, 1))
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

fn input_reader(consumer: Consumer<f32>, channels: usize) -> ElasticReader {
    ElasticReader::new(consumer, channels, INPUT_TARGET_FRAMES, BLOCK_PERIOD)
}

#[allow(clippy::too_many_arguments)]
fn run_dsp_mixer_loop(
    config: Arc<RwLock<JimpeeConfig>>,
    meters: Arc<SharedMeters>,
    mut playback_inputs: Vec<(ChannelId, ElasticReader)>,
    mut mic_input: Option<ElasticReader>,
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
    let mut output_tail = 0u32;
    let mut pacer = BlockPacer::new(BLOCK_PERIOD, Instant::now());

    while !stop.load(Ordering::Relaxed) {
        if let Some(wait) = pacer.wait_time(Instant::now()) {
            thread::sleep(wait);
            continue;
        }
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
            if !consumer.read(&mut ch_buf, 0) {
                meters.set_peak(*ch, 0.0);
                continue;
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
            if skip_local_mic_dsp {
                mic_cons.discard_all();
            } else if mic_cons.read(&mut mic_buf, 0) {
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
            output_tail = OUTPUT_TAIL_BLOCKS;
        }
        if output_tail > 0 {
            output_tail -= 1;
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
unsafe fn get_device_by_id(device_id: &str) -> windows::core::Result<IMMDevice> {
    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
    enumerator.GetDevice(PCWSTR(wide.as_ptr()))
}

/// Runs `session` until `stop`, opening it again when its device is unplugged, busy or reset.
fn keep_stream_open(
    label: &str,
    stop: &AtomicBool,
    retry_delay: Duration,
    mut session: impl FnMut() -> Result<(), String>,
) {
    let mut last_error = String::new();
    while !stop.load(Ordering::Relaxed) {
        if let Err(e) = session() {
            if e != last_error {
                log::warn!("{label}: {e}; retrying until the device is available");
                last_error = e;
            }
        }
        let retry_at = Instant::now() + retry_delay;
        while !stop.load(Ordering::Relaxed) && Instant::now() < retry_at {
            thread::sleep(retry_delay.min(Duration::from_millis(20)));
        }
    }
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
        let _ = (device_id, is_loopback, out_channels, &mut producer, stop);
    }

    #[cfg(windows)]
    {
        let _com = ComGuard::init_mta();
        let mmcss = unsafe {
            let mut idx = 0u32;
            AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut idx).ok()
        };
        let label = format!("WASAPI capture {device_id}");
        keep_stream_open(&label, &stop, RECONNECT_DELAY, || unsafe {
            capture_session(device_id, is_loopback, out_channels, &mut producer, &stop)
                .map_err(|e| e.to_string())
        });
        if let Some(h) = mmcss {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(h);
            }
        }
    }
}

/// Captures until `stop`, or returns the error that made the device unusable.
#[cfg(windows)]
unsafe fn capture_session(
    device_id: &str,
    is_loopback: bool,
    out_channels: u16,
    producer: &mut Producer<f32>,
    stop: &AtomicBool,
) -> windows::core::Result<()> {
    let client = get_device_by_id(device_id)?.Activate::<IAudioClient>(CLSCTX_ALL, None)?;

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
    let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    if is_loopback {
        flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
    }
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &fmt, None)?;
    let cap_client = client.GetService::<IAudioCaptureClient>()?;
    client.Start()?;
    log::info!(
        "WASAPI capture active: {device_id} (native_ch={native_channels}, cap_ch={cap_channels}, out_ch={out_channels}, loopback={is_loopback})"
    );

    let mut mono_scratch: Vec<f32> = Vec::with_capacity(2048);

    while !stop.load(Ordering::Relaxed) {
        if cap_client.GetNextPacketSize()? == 0 {
            thread::sleep(DEVICE_POLL);
            continue;
        }
        let mut data_ptr = std::ptr::null_mut();
        let mut num_frames = 0u32;
        let mut buf_flags = 0u32;
        cap_client.GetBuffer(&mut data_ptr, &mut num_frames, &mut buf_flags, None, None)?;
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
                    let src = std::slice::from_raw_parts(data_ptr as *const f32, out_sample_count);
                    d1.copy_from_slice(&src[..d1.len()]);
                    d2.copy_from_slice(&src[d1.len()..out_sample_count]);
                }
                chunk.commit_all();
            }
        }
        cap_client.ReleaseBuffer(num_frames)?;
    }

    let _ = client.Stop();
    Ok(())
}

fn run_wasapi_render_loop(
    device_id: &str,
    channels: u16,
    consumer: Consumer<f32>,
    stop: Arc<AtomicBool>,
) {
    #[cfg(not(windows))]
    {
        let _ = (device_id, channels, consumer, stop);
    }

    #[cfg(windows)]
    {
        let _com = ComGuard::init_mta();
        let mmcss = unsafe {
            let mut idx = 0u32;
            AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut idx).ok()
        };
        let mut reader =
            ElasticReader::new(consumer, channels as usize, OUTPUT_TARGET_FRAMES, DEVICE_POLL);
        let label = format!("WASAPI render {device_id}");
        keep_stream_open(&label, &stop, RECONNECT_DELAY, || unsafe {
            // Whatever was queued while the device was away is stale.
            reader.discard_all();
            render_session(device_id, channels, &mut reader, &stop).map_err(|e| e.to_string())
        });
        if let Some(h) = mmcss {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(h);
            }
        }
    }
}

/// Plays until `stop`, or returns the error that made the device unusable.
#[cfg(windows)]
unsafe fn render_session(
    device_id: &str,
    channels: u16,
    reader: &mut ElasticReader,
    stop: &AtomicBool,
) -> windows::core::Result<()> {
    let client = get_device_by_id(device_id)?.Activate::<IAudioClient>(CLSCTX_ALL, None)?;
    let fmt = build_f32_format(channels);
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &fmt, None)?;
    let buf_frames = client.GetBufferSize()? as usize;
    let render_client = client.GetService::<IAudioRenderClient>()?;
    client.Start()?;
    log::info!("WASAPI render active: {device_id} (ch={channels})");

    let mut block = vec![0.0_f32; BLOCK_FRAMES * channels as usize];
    while !stop.load(Ordering::Relaxed) {
        let padding = client.GetCurrentPadding()? as usize;
        if padding + BLOCK_FRAMES > buf_frames || !reader.read(&mut block, padding) {
            thread::sleep(DEVICE_POLL);
            continue;
        }
        let dst = render_client.GetBuffer(BLOCK_FRAMES as u32)? as *mut f32;
        std::ptr::copy_nonoverlapping(block.as_ptr(), dst, block.len());
        render_client.ReleaseBuffer(BLOCK_FRAMES as u32, 0)?;
    }

    let _ = client.Stop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_stream_is_reopened_until_stopped() {
        let stop = AtomicBool::new(false);
        let mut attempts = 0;
        keep_stream_open("test", &stop, Duration::from_millis(1), || {
            attempts += 1;
            if attempts == 3 {
                stop.store(true, Ordering::Relaxed);
            }
            Err("device unplugged".into())
        });
        assert_eq!(attempts, 3);
    }

    #[test]
    fn stopping_does_not_wait_for_the_retry_delay() {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let begun = Instant::now();
        let h = thread::spawn(move || {
            keep_stream_open("test", &flag, Duration::from_secs(30), || Err("busy".into()));
        });
        thread::sleep(Duration::from_millis(50));
        stop.store(true, Ordering::Relaxed);
        h.join().unwrap();
        assert!(begun.elapsed() < Duration::from_secs(2));
    }
}
