use crate::com::ComGuard;
use crate::devices::{
    auto_map_virtual_endpoints, default_physical_capture_device, default_physical_render_device,
    list_audio_devices,
};
use audio_core::{
    compute_chatmix_gains, effective_channel_gain, AudioDeviceInfo, ChannelId, DeviceFlow,
    JimpeeConfig, MeterSnapshot,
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
    Win32::Foundation::{CloseHandle, E_INVALIDARG, HANDLE, WAIT_OBJECT_0},
    Win32::Media::Audio::{
        eCapture, eConsole, eRender, EDataFlow, ERole, IAudioCaptureClient, IAudioClient,
        IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient,
        IMMNotificationClient_Impl, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_ENDPOINT_CREATE_FAILED, AUDCLNT_E_NOT_INITIALIZED,
        AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
        AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE, WAVEFORMATEX,
    },
    Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL},
    Win32::System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
        CreateWaitableTimerExW, ResetEvent, SetEvent, SetWaitableTimer, WaitForMultipleObjects,
        WaitForSingleObject, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE,
    },
    Win32::UI::Shell::PropertiesSystem::PROPERTYKEY,
};

#[cfg(windows)]
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;

const INTERNAL_SAMPLE_RATE: u32 = DEFAULT_SAMPLE_RATE as u32; // 48,000 Hz
const BLOCK_FRAMES: usize = RNNOISE_FRAME_SIZE; // 480 frames = 10 ms @ 48 kHz
const STEREO_BLOCK_SAMPLES: usize = BLOCK_FRAMES * 2;
const RING_CAPACITY_STEREO: usize = STEREO_BLOCK_SAMPLES * 12; // 120 ms safety headroom
const RING_CAPACITY_MONO: usize = BLOCK_FRAMES * 12;

/// Smooth C1-continuous soft-clipper: transparent up to `0.9`, smooth `tanh` knee approaching `1.0`.
#[inline]
pub(crate) fn soft_clip(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    let a = x.abs();
    if a <= 0.9 {
        x
    } else {
        x.signum() * (0.9 + 0.1 * ((a - 0.9) * 10.0).tanh())
    }
}

/// RAII Win32 kernel event handle for instant wake / shutdown signaling.
#[cfg(windows)]
struct WinEvent(HANDLE);

#[cfg(windows)]
unsafe impl Send for WinEvent {}
#[cfg(windows)]
unsafe impl Sync for WinEvent {}

#[cfg(windows)]
impl WinEvent {
    fn new(manual_reset: bool) -> Option<Self> {
        unsafe {
            CreateEventW(None, manual_reset, false, PCWSTR::null())
                .ok()
                .filter(|h| !h.is_invalid())
                .map(Self)
        }
    }

    fn set(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }

    fn reset(&self) {
        unsafe {
            let _ = ResetEvent(self.0);
        }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

#[cfg(windows)]
impl Drop for WinEvent {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[cfg(not(windows))]
struct WinEvent;

#[cfg(not(windows))]
impl WinEvent {
    fn new(_manual_reset: bool) -> Option<Self> {
        Some(Self)
    }
    fn set(&self) {}
    fn reset(&self) {}
}

/// RAII guard for MMCSS `"Pro Audio"` real-time thread priority.
/// Acquired AFTER `IAudioClient::Initialize` succeeds so early returns and panics never leak slots.
#[cfg(windows)]
struct MmcssGuard(HANDLE);

#[cfg(windows)]
impl MmcssGuard {
    fn register_pro_audio() -> Option<Self> {
        unsafe {
            let mut idx = 0u32;
            AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut idx)
                .ok()
                .filter(|h| !h.is_invalid())
                .map(Self)
        }
    }
}

#[cfg(windows)]
impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(self.0);
            }
        }
    }
}

/// RAII guard for Win32 high-resolution waitable timer used by the DSP mixer thread.
#[cfg(windows)]
struct HighResTimer(HANDLE);

#[cfg(windows)]
impl HighResTimer {
    fn new() -> Option<Self> {
        const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
        unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
            .or_else(|_| CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS))
            .ok()
            .filter(|h| !h.is_invalid())
            .map(Self)
        }
    }

    fn wait_duration(&self, dur: Duration, stop_event: &WinEvent) -> bool {
        let hns = (dur.as_nanos() / 100).max(1) as i64;
        let due_time = -hns;
        unsafe {
            if SetWaitableTimer(self.0, &due_time, 0, None, None, false).is_err() {
                return WaitForSingleObject(stop_event.raw(), dur.as_millis().max(1) as u32)
                    == WAIT_OBJECT_0;
            }
            let handles = [stop_event.raw(), self.0];
            WaitForMultipleObjects(&handles, false, dur.as_millis().max(1) as u32 + 50)
                == WAIT_OBJECT_0
        }
    }
}

#[cfg(windows)]
impl Drop for HighResTimer {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Tracks active audio streams atomically so `meters.running` reflects actual live audio health.
struct ActiveStreamGuard(Arc<AtomicU32>);

impl ActiveStreamGuard {
    fn acquire(counter: &Arc<AtomicU32>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter.clone())
    }
}

impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Shared device-change epochs bumped by Windows `IMMNotificationClient` callbacks.
struct DeviceEpochs {
    default_render: AtomicU64,
    default_capture: AtomicU64,
    state_changed: AtomicU64,
}

impl DeviceEpochs {
    fn new() -> Self {
        Self {
            default_render: AtomicU64::new(0),
            default_capture: AtomicU64::new(0),
            state_changed: AtomicU64::new(0),
        }
    }
}

#[cfg(windows)]
#[windows::core::implement(IMMNotificationClient)]
struct AudioDeviceNotifier {
    epochs: Arc<DeviceEpochs>,
}

#[cfg(windows)]
impl IMMNotificationClient_Impl for AudioDeviceNotifier_Impl {
    fn OnDeviceStateChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _dwnewstate: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        self.epochs.state_changed.fetch_add(1, Ordering::Release);
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        self.epochs.state_changed.fetch_add(1, Ordering::Release);
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        self.epochs.state_changed.fetch_add(1, Ordering::Release);
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        if role == eConsole {
            if flow == eRender {
                self.epochs.default_render.fetch_add(1, Ordering::Release);
            } else if flow == eCapture {
                self.epochs.default_capture.fetch_add(1, Ordering::Release);
            }
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        self.epochs.state_changed.fetch_add(1, Ordering::Release);
        Ok(())
    }
}

#[cfg(windows)]
fn run_device_notifier_thread(
    epochs: Arc<DeviceEpochs>,
    stop_flag: Arc<AtomicBool>,
    stop_event: Arc<WinEvent>,
) {
    let _com = ComGuard::init_mta();
    unsafe {
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return;
        };
        let notifier: IMMNotificationClient = AudioDeviceNotifier { epochs }.into();
        if let Err(e) = enumerator.RegisterEndpointNotificationCallback(&notifier) {
            log::warn!("RegisterEndpointNotificationCallback failed: {e}");
            return;
        }
        while !stop_flag.load(Ordering::Acquire) {
            let w = WaitForSingleObject(stop_event.raw(), INFINITE);
            if w == WAIT_OBJECT_0 {
                break;
            }
        }
        let _ = enumerator.UnregisterEndpointNotificationCallback(&notifier);
    }
}

/// Lock-free atomic metering shared between audio DSP thread and UI poller.
struct SharedMeters {
    peaks: HashMap<ChannelId, AtomicU32>,
    mic_telemetry: Mutex<MicTelemetry>,
    mic_waveform: Mutex<[f32; 32]>,
    chat_vad: AtomicU32,
    chat_waveform: Mutex<[f32; 32]>,
    active_virtual_channels: RwLock<Vec<ChannelId>>,
    mixer_running: AtomicBool,
    active_streams: Arc<AtomicU32>,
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
            mixer_running: AtomicBool::new(false),
            active_streams: Arc::new(AtomicU32::new(0)),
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
        let running = self.mixer_running.load(Ordering::Acquire)
            && self.active_streams.load(Ordering::Acquire) > 0;
        MeterSnapshot {
            peaks,
            mic_telemetry: *self.mic_telemetry.lock(),
            mic_waveform: self.mic_waveform.lock().to_vec(),
            chat_vad_probability: f32::from_bits(self.chat_vad.load(Ordering::Relaxed)),
            chat_waveform: self.chat_waveform.lock().to_vec(),
            mic_apo_active: false,
            engine_running: running,
            active_virtual_channels: self.active_virtual_channels.read().clone(),
        }
    }
}

/// Validates a saved device ID against currently active endpoints; falls back cleanly to the
/// default physical endpoint if the saved device was unplugged or removed.
fn resolve_active_device(
    saved: Option<&str>,
    devices: &[AudioDeviceInfo],
    flow: DeviceFlow,
) -> (Option<String>, bool) {
    if let Some(id) = saved.map(str::trim).filter(|s| !s.is_empty()) {
        if devices.iter().any(|d| d.id == id && d.flow == flow) {
            return (Some(id.to_string()), false);
        }
        log::warn!(
            "Saved {:?} device '{id}' is currently unavailable; falling back to default physical device",
            flow
        );
    }
    let fallback = match flow {
        DeviceFlow::Render => default_physical_render_device(devices).map(|d| d.id),
        DeviceFlow::Capture => default_physical_capture_device(devices).map(|d| d.id),
    };
    (fallback, true)
}

/// Real-time JIMPEE Audio Routing & DSP Engine.
pub struct AudioEngine {
    config: Arc<RwLock<JimpeeConfig>>,
    config_version: Arc<AtomicU64>,
    meters: Arc<SharedMeters>,
    stop_flag: Arc<AtomicBool>,
    stop_event: Arc<WinEvent>,
    personal_gate: Arc<AtomicBool>,
    personal_gate_event: Arc<WinEvent>,
    stream_gate: Arc<AtomicBool>,
    stream_gate_event: Arc<WinEvent>,
    has_virtual_playback: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    virtual_map: Arc<RwLock<HashMap<ChannelId, String>>>,
    mic_ipc: Option<Arc<MappedMicIpc>>,
    last_apo_heartbeat: Arc<AtomicU64>,
    last_apo_seen: Arc<Mutex<Option<Instant>>>,
    apo_active_flag: Arc<AtomicBool>,
}

impl AudioEngine {
    pub fn new(initial_config: JimpeeConfig) -> Self {
        let mic_ipc = MappedMicIpc::open_or_create().map(Arc::new);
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
            config_version: Arc::new(AtomicU64::new(1)),
            meters: Arc::new(SharedMeters::new()),
            stop_flag: Arc::new(AtomicBool::new(false)),
            stop_event: Arc::new(WinEvent::new(true).expect("CreateEventW(stop) failed")),
            personal_gate: Arc::new(AtomicBool::new(false)),
            personal_gate_event: Arc::new(
                WinEvent::new(false).expect("CreateEventW(personal_gate) failed"),
            ),
            stream_gate: Arc::new(AtomicBool::new(false)),
            stream_gate_event: Arc::new(
                WinEvent::new(false).expect("CreateEventW(stream_gate) failed"),
            ),
            has_virtual_playback: Arc::new(AtomicBool::new(false)),
            threads: Vec::new(),
            virtual_map: Arc::new(RwLock::new(HashMap::new())),
            mic_ipc,
            last_apo_heartbeat: Arc::new(AtomicU64::new(0)),
            last_apo_seen: Arc::new(Mutex::new(None)),
            apo_active_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn update_config(&self, cfg: JimpeeConfig) {
        if let Some(ipc) = &self.mic_ipc {
            let mic_st = cfg
                .channels
                .get(&ChannelId::Mic)
                .cloned()
                .unwrap_or_default();
            ipc.write_mic_config(&cfg.mic_dsp, mic_st.volume, mic_st.muted);
        }
        let need_personal =
            self.has_virtual_playback.load(Ordering::Acquire) || cfg.mic_dsp.sidetone_enabled;
        let prev_personal = self.personal_gate.swap(need_personal, Ordering::AcqRel);
        if prev_personal != need_personal {
            self.personal_gate_event.set();
        }
        let need_stream = cfg.streamer_mode.enabled;
        let prev_stream = self.stream_gate.swap(need_stream, Ordering::AcqRel);
        if prev_stream != need_stream {
            self.stream_gate_event.set();
        }

        *self.config.write() = cfg;
        self.config_version.fetch_add(1, Ordering::Release);
    }

    pub fn virtual_endpoint_map(&self) -> HashMap<ChannelId, String> {
        self.virtual_map.read().clone()
    }

    fn refresh_apo_liveness(&self) -> Option<audio_ipc::ApoLiveTelemetry> {
        let ipc = self.mic_ipc.as_ref()?;
        let apo = ipc.read_apo_telemetry();
        let prev = self
            .last_apo_heartbeat
            .swap(apo.heartbeat, Ordering::AcqRel);
        let mut seen = self.last_apo_seen.lock();
        if apo.heartbeat != prev && apo.heartbeat != 0 {
            *seen = Some(Instant::now());
        }
        let live = seen.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
        self.apo_active_flag.store(live, Ordering::Release);
        Some(apo)
    }

    pub fn meter_snapshot(&self) -> MeterSnapshot {
        let mut snap = self.meters.snapshot();
        if let Some(apo) = self.refresh_apo_liveness() {
            let live = self.apo_active_flag.load(Ordering::Acquire);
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
        self.stop_flag.store(false, Ordering::Release);
        self.stop_event.reset();
        self.meters.active_streams.store(0, Ordering::Release);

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

        // Validate saved device IDs against active devices (graceful fallback to default if unplugged)
        let saved_personal = cfg_snapshot
            .channels
            .get(&ChannelId::Master)
            .and_then(|c| c.device_id.as_deref());
        let (personal_out_id, personal_follow_default) =
            resolve_active_device(saved_personal, &devices, DeviceFlow::Render);

        let stream_out_id = cfg_snapshot
            .streamer_mode
            .stream_device_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter(|id| {
                devices
                    .iter()
                    .any(|d| d.id == *id && d.flow == DeviceFlow::Render)
            })
            .filter(|id| personal_out_id.as_deref() != Some(*id))
            .map(String::from);

        let saved_mic = cfg_snapshot
            .channels
            .get(&ChannelId::Mic)
            .and_then(|c| c.device_id.as_deref());
        let (mic_in_id, mic_follow_default) =
            resolve_active_device(saved_mic, &devices, DeviceFlow::Capture);

        let processed_mic_out_id = vmap.get(&ChannelId::Mic).cloned();

        let epochs = Arc::new(DeviceEpochs::new());

        #[cfg(windows)]
        {
            let ep = epochs.clone();
            let stop_f = self.stop_flag.clone();
            let stop_e = self.stop_event.clone();
            if let Ok(h) = thread::Builder::new()
                .name("jimpee-dev-notify".into())
                .spawn(move || {
                    run_device_notifier_thread(ep, stop_f, stop_e);
                })
            {
                self.threads.push(h);
            }
        }

        // Ring buffers: per-virtual-playback-channel capture -> DSP mixer
        let mut playback_consumers: Vec<(ChannelId, Consumer<f32>)> = Vec::new();

        for ch in ChannelId::PLAYBACK_CHANNELS {
            if let Some(virt_dev_id) = vmap.get(&ch).cloned() {
                // Extended feedback-loop guard: never loopback-capture any endpoint we render into
                if personal_out_id.as_deref() == Some(virt_dev_id.as_str())
                    || stream_out_id.as_deref() == Some(virt_dev_id.as_str())
                    || processed_mic_out_id.as_deref() == Some(virt_dev_id.as_str())
                {
                    log::warn!(
                        "Skipping loopback capture on {:?} ({virt_dev_id}) to prevent acoustic feedback loop",
                        ch
                    );
                    continue;
                }
                let (prod, cons) = RingBuffer::<f32>::new(RING_CAPACITY_STEREO);
                playback_consumers.push((ch, cons));

                let stop = self.stop_flag.clone();
                let stop_ev = self.stop_event.clone();
                let ep = epochs.clone();
                let active_ctr = self.meters.active_streams.clone();
                let name = format!("jimpee-cap-{}", ch.label().to_lowercase());
                if let Ok(h) = thread::Builder::new().name(name).spawn(move || {
                    run_wasapi_capture_loop(
                        &virt_dev_id,
                        true,
                        2,
                        false,
                        prod,
                        stop,
                        stop_ev,
                        ep,
                        active_ctr,
                    );
                }) {
                    self.threads.push(h);
                }
            }
        }

        let has_vplay = !playback_consumers.is_empty();
        self.has_virtual_playback
            .store(has_vplay, Ordering::Release);

        // Set lazy render gates so idle output streams aren't opened when unused, while still
        // waking instantaneously if the user toggles sidetone or streamer mode at runtime.
        let need_personal = has_vplay || cfg_snapshot.mic_dsp.sidetone_enabled;
        self.personal_gate.store(need_personal, Ordering::Release);
        self.personal_gate_event.reset();
        let need_stream = cfg_snapshot.streamer_mode.enabled;
        self.stream_gate.store(need_stream, Ordering::Release);
        self.stream_gate_event.reset();

        // Physical Mic capture -> DSP mixer
        let mic_consumer = if let Some(mic_id) = mic_in_id {
            let (prod, cons) = RingBuffer::<f32>::new(RING_CAPACITY_MONO);
            let stop = self.stop_flag.clone();
            let stop_ev = self.stop_event.clone();
            let ep = epochs.clone();
            let active_ctr = self.meters.active_streams.clone();
            if let Ok(h) = thread::Builder::new()
                .name("jimpee-cap-mic".into())
                .spawn(move || {
                    run_wasapi_capture_loop(
                        &mic_id,
                        false,
                        1,
                        mic_follow_default,
                        prod,
                        stop,
                        stop_ev,
                        ep,
                        active_ctr,
                    );
                })
            {
                self.threads.push(h);
            }
            Some(cons)
        } else {
            None
        };

        // Personal render output (on-demand gated by `personal_gate`)
        let personal_prod = if let Some(out_id) = personal_out_id {
            let (prod, cons) = RingBuffer::<f32>::new(RING_CAPACITY_STEREO);
            let stop = self.stop_flag.clone();
            let stop_ev = self.stop_event.clone();
            let gate = self.personal_gate.clone();
            let gate_ev = self.personal_gate_event.clone();
            let ep = epochs.clone();
            let active_ctr = self.meters.active_streams.clone();
            if let Ok(h) = thread::Builder::new()
                .name("jimpee-out-personal".into())
                .spawn(move || {
                    run_wasapi_render_loop(
                        &out_id,
                        2,
                        personal_follow_default,
                        cons,
                        stop,
                        stop_ev,
                        gate,
                        gate_ev,
                        ep,
                        active_ctr,
                    );
                })
            {
                self.threads.push(h);
            }
            Some(prod)
        } else {
            None
        };

        // Stream render output (on-demand gated by `stream_gate`)
        let stream_prod = if let Some(out_id) = stream_out_id {
            let (prod, cons) = RingBuffer::<f32>::new(RING_CAPACITY_STEREO);
            let stop = self.stop_flag.clone();
            let stop_ev = self.stop_event.clone();
            let gate = self.stream_gate.clone();
            let gate_ev = self.stream_gate_event.clone();
            let ep = epochs.clone();
            let active_ctr = self.meters.active_streams.clone();
            if let Ok(h) = thread::Builder::new()
                .name("jimpee-out-stream".into())
                .spawn(move || {
                    run_wasapi_render_loop(
                        &out_id, 2, false, cons, stop, stop_ev, gate, gate_ev, ep, active_ctr,
                    );
                })
            {
                self.threads.push(h);
            }
            Some(prod)
        } else {
            None
        };

        // Processed virtual mic output
        let mic_out_prod = if let Some(out_id) = processed_mic_out_id {
            let (prod, cons) = RingBuffer::<f32>::new(RING_CAPACITY_STEREO);
            let stop = self.stop_flag.clone();
            let stop_ev = self.stop_event.clone();
            let gate = Arc::new(AtomicBool::new(true));
            let gate_ev = Arc::new(WinEvent::new(false).expect("CreateEventW(mic_gate) failed"));
            let ep = epochs.clone();
            let active_ctr = self.meters.active_streams.clone();
            if let Ok(h) = thread::Builder::new()
                .name("jimpee-out-mic".into())
                .spawn(move || {
                    run_wasapi_render_loop(
                        &out_id, 2, false, cons, stop, stop_ev, gate, gate_ev, ep, active_ctr,
                    );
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
        let cfg_ver = self.config_version.clone();
        let meters = self.meters.clone();
        let stop = self.stop_flag.clone();
        let stop_ev = self.stop_event.clone();
        let apo_active = self.apo_active_flag.clone();
        let mic_ipc = self.mic_ipc.clone();
        let last_apo_hb = self.last_apo_heartbeat.clone();
        let last_apo_seen = self.last_apo_seen.clone();
        meters.mixer_running.store(true, Ordering::Release);

        if let Ok(h) = thread::Builder::new()
            .name("jimpee-dsp-mixer".into())
            .spawn(move || {
                run_dsp_mixer_loop(
                    cfg_arc,
                    cfg_ver,
                    meters,
                    playback_consumers,
                    mic_consumer,
                    personal_prod,
                    stream_prod,
                    mic_out_prod,
                    stop,
                    stop_ev,
                    apo_active,
                    mic_ipc,
                    last_apo_hb,
                    last_apo_seen,
                );
            })
        {
            self.threads.push(h);
        }
    }

    /// Signals all audio threads to stop without blocking the caller.
    pub fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        self.stop_event.set();
        self.personal_gate_event.set();
        self.stream_gate_event.set();
        self.meters.mixer_running.store(false, Ordering::Release);
    }

    pub fn stop(&mut self) {
        self.signal_stop();
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
        self.meters.active_streams.store(0, Ordering::Release);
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
    config_version: Arc<AtomicU64>,
    meters: Arc<SharedMeters>,
    mut playback_inputs: Vec<(ChannelId, Consumer<f32>)>,
    mut mic_input: Option<Consumer<f32>>,
    mut personal_out: Option<Producer<f32>>,
    mut stream_out: Option<Producer<f32>>,
    mut mic_out: Option<Producer<f32>>,
    stop: Arc<AtomicBool>,
    stop_event: Arc<WinEvent>,
    apo_active: Arc<AtomicBool>,
    mic_ipc: Option<Arc<MappedMicIpc>>,
    last_apo_heartbeat: Arc<AtomicU64>,
    last_apo_seen: Arc<Mutex<Option<Instant>>>,
) {
    #[cfg(windows)]
    let _mmcss = MmcssGuard::register_pro_audio();
    #[cfg(windows)]
    let timer = HighResTimer::new();

    let mut ch_chains: HashMap<ChannelId, ChannelDspChain> = HashMap::new();
    for ch in ChannelId::PLAYBACK_CHANNELS {
        ch_chains.insert(ch, ChannelDspChain::new(DEFAULT_SAMPLE_RATE));
    }
    let mut mic_chain = MicDspChain::new(DEFAULT_SAMPLE_RATE);

    let mut cached_cfg = config.read().clone();
    let mut last_cfg_ver = config_version.load(Ordering::Acquire);
    for ch in ChannelId::PLAYBACK_CHANNELS {
        if let (Some(chain), Some(dsp_cfg)) =
            (ch_chains.get_mut(&ch), cached_cfg.channel_dsp.get(&ch))
        {
            chain.update_config(dsp_cfg);
        }
    }
    mic_chain.update_config(&cached_cfg.mic_dsp);

    let mut personal_mix = vec![0.0_f32; STEREO_BLOCK_SAMPLES];
    let mut stream_mix = vec![0.0_f32; STEREO_BLOCK_SAMPLES];
    let mut ch_buf = vec![0.0_f32; STEREO_BLOCK_SAMPLES];
    let mut mic_buf = vec![0.0_f32; BLOCK_FRAMES];
    let mut mic_stereo_buf = vec![0.0_f32; STEREO_BLOCK_SAMPLES];

    let mut tick_counter = 0u32;
    let block_dur = Duration::from_millis(10);
    let mut next_deadline = Instant::now() + block_dur;

    while !stop.load(Ordering::Acquire) {
        personal_mix.fill(0.0);
        stream_mix.fill(0.0);

        // Lock-free dirty check: only clone config & reconfigure DSP when update_config() ran
        let cur_ver = config_version.load(Ordering::Acquire);
        if cur_ver != last_cfg_ver {
            if let Some(guard) = config.try_read() {
                cached_cfg = guard.clone();
                drop(guard);
                for ch in ChannelId::PLAYBACK_CHANNELS {
                    if let (Some(chain), Some(dsp_cfg)) =
                        (ch_chains.get_mut(&ch), cached_cfg.channel_dsp.get(&ch))
                    {
                        chain.update_config(dsp_cfg);
                    }
                }
                mic_chain.update_config(&cached_cfg.mic_dsp);
                last_cfg_ver = cur_ver;
            }
        }

        // Refresh Direct Mic APO heartbeat directly in the engine (~every 200ms) so `apo_active`
        // stays accurate even when JIMPEE is hidden in tray and UI stops polling meter_snapshot().
        if tick_counter.is_multiple_of(20) {
            if let Some(ipc) = &mic_ipc {
                let hb = ipc.read_apo_telemetry().heartbeat;
                let prev = last_apo_heartbeat.swap(hb, Ordering::AcqRel);
                if let Some(mut seen) = last_apo_seen.try_lock() {
                    if hb != prev && hb != 0 {
                        *seen = Some(Instant::now());
                    }
                    let live = seen.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
                    apo_active.store(live, Ordering::Release);
                }
            }
        }
        tick_counter = tick_counter.wrapping_add(1);

        let master = cached_cfg
            .channels
            .get(&ChannelId::Master)
            .cloned()
            .unwrap_or_default();
        let (cm_game, cm_chat) = compute_chatmix_gains(cached_cfg.chatmix);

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
                    if let Some(mut wave) = meters.chat_waveform.try_lock() {
                        let stride = BLOCK_FRAMES / 32;
                        for (i, slot) in wave.iter_mut().enumerate() {
                            let f_idx = (i * stride).min(BLOCK_FRAMES - 1);
                            let mono = 0.5 * (ch_buf[f_idx * 2] + ch_buf[f_idx * 2 + 1]);
                            *slot = *slot * 0.45 + mono * 0.55;
                        }
                    }
                }
                let ch_state = cached_cfg.channels.get(ch).cloned().unwrap_or_default();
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

                if cached_cfg.streamer_mode.enabled {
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
        // Skip duplicate RNNoise/DeepFilterNet processing when Direct Mic APO is already live
        // in audiodg.exe and neither Sidetone, Streamer Mode, nor Virtual Mic output needs a copy.
        let mut mic_has_audio = false;
        let skip_local_mic_dsp = apo_active.load(Ordering::Acquire)
            && !cached_cfg.mic_dsp.sidetone_enabled
            && !cached_cfg.streamer_mode.enabled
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

                let mic_state = cached_cfg
                    .channels
                    .get(&ChannelId::Mic)
                    .cloned()
                    .unwrap_or_default();
                let telemetry = mic_chain.process_mono(&mut mic_buf);
                let mic_gain = if mic_state.muted {
                    0.0
                } else {
                    mic_state.volume
                };

                for s in &mut mic_buf {
                    *s = soft_clip(*s * mic_gain);
                }

                meters.set_peak(ChannelId::Mic, telemetry.peak * mic_gain);
                if let Some(mut tel) = meters.mic_telemetry.try_lock() {
                    *tel = telemetry;
                }

                if let Some(mut wave) = meters.mic_waveform.try_lock() {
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
                if cached_cfg.mic_dsp.sidetone_enabled
                    && cached_cfg.mic_dsp.sidetone_volume > 0.001
                    && !mic_state.muted
                {
                    let st = cached_cfg.mic_dsp.sidetone_volume.clamp(0.0, 1.0);
                    mic_has_audio = true;
                    for i in 0..BLOCK_FRAMES {
                        let s = mic_buf[i] * st;
                        personal_mix[i * 2] += s;
                        personal_mix[i * 2 + 1] += s;
                    }
                }

                // Include Mic in Stream Mix when Streamer Mode is active
                if cached_cfg.streamer_mode.enabled
                    && !mic_state.stream_muted
                    && !master.stream_muted
                {
                    let sm_gain = mic_state.stream_volume * master.stream_volume;
                    for i in 0..BLOCK_FRAMES {
                        let s = mic_buf[i] * sm_gain;
                        stream_mix[i * 2] += s;
                        stream_mix[i * 2 + 1] += s;
                    }
                }
            }
        }

        // 3. Soft-clip Master (smooth tanh knee above 0.9) & push to Personal Output
        let mut master_peak = 0.0_f32;
        for s in &mut personal_mix {
            *s = soft_clip(*s);
            master_peak = master_peak.max(s.abs());
        }
        meters.set_peak(ChannelId::Master, master_peak);

        if any_playback_audio || mic_has_audio || !playback_inputs.is_empty() {
            if let Some(p_out) = &mut personal_out {
                if let Ok(mut chunk) = p_out.write_chunk(STEREO_BLOCK_SAMPLES) {
                    let (d1, d2) = chunk.as_mut_slices();
                    d1.copy_from_slice(&personal_mix[..d1.len()]);
                    d2.copy_from_slice(&personal_mix[d1.len()..STEREO_BLOCK_SAMPLES]);
                    chunk.commit_all();
                }
            }
        }

        if cached_cfg.streamer_mode.enabled {
            for s in &mut stream_mix {
                *s = soft_clip(*s);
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

        // Drift-free high-resolution 10 ms pacing (wakes immediately on stop_event)
        let now = Instant::now();
        if let Some(remaining) = next_deadline.checked_duration_since(now) {
            #[cfg(windows)]
            {
                let stopped = if let Some(t) = &timer {
                    t.wait_duration(remaining, &stop_event)
                } else {
                    unsafe {
                        WaitForSingleObject(stop_event.raw(), remaining.as_millis().max(1) as u32)
                            == WAIT_OBJECT_0
                    }
                };
                if stopped {
                    break;
                }
            }
            #[cfg(not(windows))]
            {
                let _ = &stop_event;
                thread::sleep(remaining);
            }
            next_deadline += block_dur;
        } else {
            // Fell behind > 1 block; resync deadline without spinning
            next_deadline = now + block_dur;
        }
    }

    meters.mixer_running.store(false, Ordering::Release);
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
fn is_device_lost_error(err: &windows::core::Error) -> bool {
    let code = err.code();
    code == AUDCLNT_E_DEVICE_INVALIDATED
        || code == AUDCLNT_E_SERVICE_NOT_RUNNING
        || code == AUDCLNT_E_ENDPOINT_CREATE_FAILED
        || code == AUDCLNT_E_NOT_INITIALIZED
        || code == AUDCLNT_E_RESOURCES_INVALIDATED
}

#[cfg(windows)]
fn wait_stop_or_backoff(stop: &AtomicBool, stop_event: &WinEvent, ms: u32) -> bool {
    if stop.load(Ordering::Acquire) {
        return true;
    }
    unsafe {
        WaitForSingleObject(stop_event.raw(), ms) == WAIT_OBJECT_0 || stop.load(Ordering::Acquire)
    }
}

#[cfg(windows)]
unsafe fn get_device_by_id(device_id: &str) -> Option<IMMDevice> {
    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
    let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
    enumerator.GetDevice(PCWSTR(wide.as_ptr())).ok()
}

#[cfg(windows)]
unsafe fn resolve_capture_device(device_id: &str, follow_default: bool) -> Option<IMMDevice> {
    if follow_default {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        if let Ok(dev) = enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) {
            return Some(dev);
        }
    }
    get_device_by_id(device_id)
}

#[cfg(windows)]
unsafe fn resolve_render_device(device_id: &str, follow_default: bool) -> Option<IMMDevice> {
    if follow_default {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        if let Ok(dev) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
            return Some(dev);
        }
    }
    get_device_by_id(device_id)
}

#[allow(clippy::too_many_arguments)]
fn run_wasapi_capture_loop(
    device_id: &str,
    is_loopback: bool,
    out_channels: u16,
    follow_default: bool,
    mut producer: Producer<f32>,
    stop: Arc<AtomicBool>,
    stop_event: Arc<WinEvent>,
    epochs: Arc<DeviceEpochs>,
    active_streams: Arc<AtomicU32>,
) {
    #[cfg(not(windows))]
    {
        let _ = (
            device_id,
            is_loopback,
            out_channels,
            follow_default,
            producer,
            stop,
            stop_event,
            epochs,
            active_streams,
        );
    }

    #[cfg(windows)]
    {
        let _com = ComGuard::init_mta();
        let mut backoff_ms = 150u32;
        let mut mono_scratch: Vec<f32> = Vec::with_capacity(2048);

        while !stop.load(Ordering::Acquire) {
            let start_cap_epoch = epochs.default_capture.load(Ordering::Acquire);

            let session_ok = unsafe {
                if let Some(device) = resolve_capture_device(device_id, follow_default) {
                    run_single_capture_session(
                        &device,
                        device_id,
                        is_loopback,
                        out_channels,
                        follow_default,
                        start_cap_epoch,
                        &mut producer,
                        &mut mono_scratch,
                        &stop,
                        &stop_event,
                        &epochs,
                        &active_streams,
                    )
                } else {
                    log::warn!(
                        "Capture device unavailable: {device_id}; retrying in {backoff_ms}ms"
                    );
                    false
                }
            };

            if stop.load(Ordering::Acquire) {
                break;
            }
            if session_ok {
                backoff_ms = 150;
            } else {
                if wait_stop_or_backoff(&stop, &stop_event, backoff_ms) {
                    break;
                }
                backoff_ms = (backoff_ms * 2).min(2000);
            }
        }
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
unsafe fn run_single_capture_session(
    device: &IMMDevice,
    device_id: &str,
    is_loopback: bool,
    out_channels: u16,
    follow_default: bool,
    start_cap_epoch: u64,
    producer: &mut Producer<f32>,
    mono_scratch: &mut Vec<f32>,
    stop: &AtomicBool,
    stop_event: &WinEvent,
    epochs: &DeviceEpochs,
    active_streams: &Arc<AtomicU32>,
) -> bool {
    let Ok(client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
        log::warn!("Failed to activate capture IAudioClient for {device_id}");
        return false;
    };

    let native_channels = match client.GetMixFormat() {
        Ok(ptr) if !ptr.is_null() => {
            let ch = (*ptr).nChannels.clamp(1, 8);
            CoTaskMemFree(Some(ptr as *const _));
            ch
        }
        _ => out_channels.max(1),
    };

    let cap_channels = if out_channels == 1 {
        native_channels.min(2)
    } else {
        out_channels
    };

    let fmt = build_f32_format(cap_channels);
    let mut base_flags =
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    if is_loopback {
        base_flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
    }

    let hns_duration = 200_000i64;
    let audio_event = WinEvent::new(false);
    let mut use_event_callback = false;

    if let Some(ev) = &audio_event {
        let ev_flags = base_flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        match client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            ev_flags,
            hns_duration,
            0,
            &fmt as *const WAVEFORMATEX,
            None,
        ) {
            Ok(()) => {
                if client.SetEventHandle(ev.raw()).is_ok() {
                    use_event_callback = true;
                } else {
                    log::warn!("SetEventHandle failed on capture {device_id}");
                    return false;
                }
            }
            Err(e)
                if is_loopback
                    && (e.code() == E_INVALIDARG || e.code() == AUDCLNT_E_UNSUPPORTED_FORMAT) =>
            {
                // Some loopback virtual drivers reject EVENTCALLBACK; re-activate without it.
                log::debug!(
                    "Loopback EVENTCALLBACK unsupported on {device_id} ({e}); falling back to timed wait"
                );
                let Ok(fallback_client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
                    return false;
                };
                if let Err(e2) = fallback_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    base_flags,
                    hns_duration,
                    0,
                    &fmt as *const WAVEFORMATEX,
                    None,
                ) {
                    log::warn!("WASAPI loopback Initialize fallback failed ({device_id}): {e2}");
                    return false;
                }
                return run_capture_packet_loop(
                    &fallback_client,
                    device_id,
                    cap_channels,
                    out_channels,
                    follow_default,
                    start_cap_epoch,
                    None,
                    producer,
                    mono_scratch,
                    stop,
                    stop_event,
                    epochs,
                    active_streams,
                );
            }
            Err(e) => {
                log::warn!(
                    "WASAPI capture Initialize failed ({device_id}, ch={cap_channels}, loopback={is_loopback}): {e}"
                );
                return false;
            }
        }
    } else if let Err(e) = client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        base_flags,
        hns_duration,
        0,
        &fmt as *const WAVEFORMATEX,
        None,
    ) {
        log::warn!("WASAPI capture Initialize failed ({device_id}): {e}");
        return false;
    }

    log::info!(
        "WASAPI capture active: {device_id} (native_ch={native_channels}, cap_ch={cap_channels}, out_ch={out_channels}, loopback={is_loopback}, event_driven={use_event_callback})"
    );

    run_capture_packet_loop(
        &client,
        device_id,
        cap_channels,
        out_channels,
        follow_default,
        start_cap_epoch,
        if use_event_callback {
            audio_event.as_ref()
        } else {
            None
        },
        producer,
        mono_scratch,
        stop,
        stop_event,
        epochs,
        active_streams,
    )
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
unsafe fn run_capture_packet_loop(
    client: &IAudioClient,
    device_id: &str,
    cap_channels: u16,
    out_channels: u16,
    follow_default: bool,
    start_cap_epoch: u64,
    audio_event: Option<&WinEvent>,
    producer: &mut Producer<f32>,
    mono_scratch: &mut Vec<f32>,
    stop: &AtomicBool,
    stop_event: &WinEvent,
    epochs: &DeviceEpochs,
    active_streams: &Arc<AtomicU32>,
) -> bool {
    let Ok(cap_client) = client.GetService::<IAudioCaptureClient>() else {
        return false;
    };
    if let Err(e) = client.Start() {
        log::warn!("WASAPI capture Start failed ({device_id}): {e}");
        return false;
    }

    // Acquire MMCSS and stream health guards ONLY AFTER Initialize + Start succeed
    let _mmcss = MmcssGuard::register_pro_audio();
    let _stream_guard = ActiveStreamGuard::acquire(active_streams);
    let mut saw_healthy_packet = false;

    while !stop.load(Ordering::Acquire) {
        if follow_default && epochs.default_capture.load(Ordering::Acquire) != start_cap_epoch {
            log::info!("Default capture device changed; rebinding capture stream");
            let _ = client.Stop();
            return true;
        }

        // Wait on [stop_event, audio_event] (or timed stop_event wait if fallback mode)
        if let Some(ev) = audio_event {
            let handles = [stop_event.raw(), ev.raw()];
            let w = WaitForMultipleObjects(&handles, false, 25);
            if w == WAIT_OBJECT_0 {
                break;
            }
        } else if WaitForSingleObject(stop_event.raw(), 5) == WAIT_OBJECT_0 {
            break;
        }

        let mut device_lost = false;
        loop {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let packet_len = match cap_client.GetNextPacketSize() {
                Ok(n) => n,
                Err(e) => {
                    log::warn!("WASAPI capture GetNextPacketSize failed ({device_id}): {e}");
                    device_lost = true;
                    break;
                }
            };
            if packet_len == 0 {
                break;
            }

            let mut data_ptr = std::ptr::null_mut();
            let mut num_frames = 0u32;
            let mut buf_flags = 0u32;
            if let Err(e) =
                cap_client.GetBuffer(&mut data_ptr, &mut num_frames, &mut buf_flags, None, None)
            {
                log::warn!("WASAPI capture GetBuffer failed ({device_id}): {e}");
                if is_device_lost_error(&e) {
                    device_lost = true;
                }
                break;
            }

            let frames = num_frames as usize;
            if frames > 0 {
                saw_healthy_packet = true;
                // Check AUDCLNT_BUFFERFLAGS_SILENT BEFORE checking data_ptr.is_null()
                // (WASAPI permits null data_ptr when the SILENT flag is set).
                let is_silent = (buf_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                let out_sample_count = frames * (out_channels as usize);

                if out_channels == 1 && cap_channels >= 2 {
                    mono_scratch.clear();
                    if is_silent {
                        mono_scratch.resize(frames, 0.0);
                    } else if !data_ptr.is_null() {
                        let src = std::slice::from_raw_parts(
                            data_ptr as *const f32,
                            frames * (cap_channels as usize),
                        );
                        // Sum L + R (clamped) so a single XLR mic on Focusrite Input 1 OR 2 keeps full gain
                        for frame in src.chunks_exact(cap_channels as usize) {
                            mono_scratch.push((frame[0] + frame[1]).clamp(-1.0, 1.0));
                        }
                    }
                    if mono_scratch.len() == frames {
                        if let Ok(mut chunk) = producer.write_chunk(frames) {
                            let (d1, d2) = chunk.as_mut_slices();
                            d1.copy_from_slice(&mono_scratch[..d1.len()]);
                            d2.copy_from_slice(&mono_scratch[d1.len()..frames]);
                            chunk.commit_all();
                        }
                    }
                } else if is_silent || !data_ptr.is_null() {
                    if let Ok(mut chunk) = producer.write_chunk(out_sample_count) {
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
            }

            if let Err(e) = cap_client.ReleaseBuffer(num_frames) {
                log::warn!("WASAPI capture ReleaseBuffer failed ({device_id}): {e}");
                if is_device_lost_error(&e) {
                    device_lost = true;
                }
                break;
            }
        }

        if device_lost {
            break;
        }
    }

    let _ = client.Stop();
    saw_healthy_packet
}

#[allow(clippy::too_many_arguments)]
fn run_wasapi_render_loop(
    device_id: &str,
    channels: u16,
    follow_default: bool,
    mut consumer: Consumer<f32>,
    stop: Arc<AtomicBool>,
    stop_event: Arc<WinEvent>,
    active_gate: Arc<AtomicBool>,
    gate_event: Arc<WinEvent>,
    epochs: Arc<DeviceEpochs>,
    active_streams: Arc<AtomicU32>,
) {
    #[cfg(not(windows))]
    {
        let _ = (
            device_id,
            channels,
            follow_default,
            consumer,
            stop,
            stop_event,
            active_gate,
            gate_event,
            epochs,
            active_streams,
        );
    }

    #[cfg(windows)]
    {
        let _com = ComGuard::init_mta();
        let mut backoff_ms = 150u32;

        while !stop.load(Ordering::Acquire) {
            // On-demand gating: do not open WASAPI render stream when unused (0% idle CPU)
            if !active_gate.load(Ordering::Acquire) {
                let avail = consumer.slots();
                if avail > 0 {
                    if let Ok(chunk) = consumer.read_chunk(avail) {
                        chunk.commit_all();
                    }
                }
                unsafe {
                    let handles = [stop_event.raw(), gate_event.raw()];
                    if WaitForMultipleObjects(&handles, false, INFINITE) == WAIT_OBJECT_0 {
                        break;
                    }
                }
                backoff_ms = 150;
                continue;
            }

            let start_ren_epoch = epochs.default_render.load(Ordering::Acquire);

            let session_ok = unsafe {
                if let Some(device) = resolve_render_device(device_id, follow_default) {
                    run_single_render_session(
                        &device,
                        device_id,
                        channels,
                        follow_default,
                        start_ren_epoch,
                        &mut consumer,
                        &stop,
                        &stop_event,
                        &active_gate,
                        &epochs,
                        &active_streams,
                    )
                } else {
                    log::warn!(
                        "Render device unavailable: {device_id}; retrying in {backoff_ms}ms"
                    );
                    false
                }
            };

            // Drain stale samples while disconnected so mixer never backs up
            let avail = consumer.slots();
            if avail > 0 {
                if let Ok(chunk) = consumer.read_chunk(avail) {
                    chunk.commit_all();
                }
            }

            if stop.load(Ordering::Acquire) {
                break;
            }
            if !active_gate.load(Ordering::Acquire) {
                continue;
            }
            if session_ok {
                backoff_ms = 150;
            } else {
                if wait_stop_or_backoff(&stop, &stop_event, backoff_ms) {
                    break;
                }
                backoff_ms = (backoff_ms * 2).min(2000);
            }
        }
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
unsafe fn run_single_render_session(
    device: &IMMDevice,
    device_id: &str,
    channels: u16,
    follow_default: bool,
    start_ren_epoch: u64,
    consumer: &mut Consumer<f32>,
    stop: &AtomicBool,
    stop_event: &WinEvent,
    active_gate: &AtomicBool,
    epochs: &DeviceEpochs,
    active_streams: &Arc<AtomicU32>,
) -> bool {
    let Ok(client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
        log::warn!("Failed to activate render IAudioClient for {device_id}");
        return false;
    };

    let fmt = build_f32_format(channels);
    let audio_event = WinEvent::new(false);
    let base_flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    let hns_duration = 200_000i64;

    let mut use_event_callback = false;
    if let Some(ev) = &audio_event {
        let ev_flags = base_flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        if let Err(e) = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            ev_flags,
            hns_duration,
            0,
            &fmt as *const WAVEFORMATEX,
            None,
        ) {
            log::warn!("WASAPI render Initialize failed ({device_id}): {e}");
            return false;
        }
        if let Err(e) = client.SetEventHandle(ev.raw()) {
            log::warn!("WASAPI render SetEventHandle failed ({device_id}): {e}");
            return false;
        }
        use_event_callback = true;
    } else if let Err(e) = client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        base_flags,
        hns_duration,
        0,
        &fmt as *const WAVEFORMATEX,
        None,
    ) {
        log::warn!("WASAPI render Initialize failed ({device_id}): {e}");
        return false;
    }

    let Ok(buf_frames) = client.GetBufferSize() else {
        return false;
    };
    let Ok(render_client) = client.GetService::<IAudioRenderClient>() else {
        return false;
    };

    // Pre-fill initial buffer with silence before Start() per WASAPI best practices
    if let Ok(_dst) = render_client.GetBuffer(buf_frames) {
        let _ = render_client.ReleaseBuffer(buf_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
    }

    if let Err(e) = client.Start() {
        log::warn!("WASAPI render Start failed ({device_id}): {e}");
        return false;
    }

    log::info!(
        "WASAPI render active: {device_id} (ch={channels}, event_driven={use_event_callback})"
    );

    // Acquire MMCSS and stream health guards ONLY AFTER Initialize + Start succeed
    let _mmcss = MmcssGuard::register_pro_audio();
    let _stream_guard = ActiveStreamGuard::acquire(active_streams);
    let mut rendered_ok = false;

    while !stop.load(Ordering::Acquire) && active_gate.load(Ordering::Acquire) {
        if follow_default && epochs.default_render.load(Ordering::Acquire) != start_ren_epoch {
            log::info!("Default render device changed; rebinding render stream");
            let _ = client.Stop();
            return true;
        }

        if let Some(ev) = audio_event.as_ref().filter(|_| use_event_callback) {
            let handles = [stop_event.raw(), ev.raw()];
            if WaitForMultipleObjects(&handles, false, 25) == WAIT_OBJECT_0 {
                break;
            }
        } else if WaitForSingleObject(stop_event.raw(), 5) == WAIT_OBJECT_0 {
            break;
        }

        if !active_gate.load(Ordering::Acquire) {
            break;
        }

        // Match HRESULT explicitly — NEVER unwrap_or(0) which caused RT 100% CPU busy-spin!
        let padding = match client.GetCurrentPadding() {
            Ok(p) => p,
            Err(e) => {
                log::warn!("WASAPI render GetCurrentPadding failed ({device_id}): {e}");
                break;
            }
        };

        let avail_frames = buf_frames.saturating_sub(padding) as usize;
        if avail_frames == 0 {
            continue;
        }

        let avail_samples_in_ring = consumer.slots();
        let frames_from_ring = avail_frames.min(avail_samples_in_ring / channels as usize);

        if frames_from_ring > 0 {
            let samples_to_write = frames_from_ring * channels as usize;
            match render_client.GetBuffer(frames_from_ring as u32) {
                Ok(dst_ptr) if !dst_ptr.is_null() => {
                    let dst = std::slice::from_raw_parts_mut(dst_ptr as *mut f32, samples_to_write);
                    if let Ok(chunk) = consumer.read_chunk(samples_to_write) {
                        let (s1, s2) = chunk.as_slices();
                        dst[..s1.len()].copy_from_slice(s1);
                        dst[s1.len()..samples_to_write].copy_from_slice(s2);
                        chunk.commit_all();
                    } else {
                        dst.fill(0.0);
                    }
                    if let Err(e) = render_client.ReleaseBuffer(frames_from_ring as u32, 0) {
                        log::warn!("WASAPI render ReleaseBuffer failed ({device_id}): {e}");
                        if is_device_lost_error(&e) {
                            break;
                        }
                    } else {
                        rendered_ok = true;
                    }
                }
                Ok(_) => {
                    let _ = render_client.ReleaseBuffer(0, 0);
                }
                Err(e) => {
                    log::warn!("WASAPI render GetBuffer failed ({device_id}): {e}");
                    if is_device_lost_error(&e) {
                        break;
                    }
                    // Guard against tight spin on transient non-fatal error
                    if wait_stop_or_backoff(stop, stop_event, 5) {
                        break;
                    }
                }
            }
        } else if padding == 0 {
            // Buffer ran dry while active: feed explicit silence to avoid DAC underrun glitches
            let sil_frames = avail_frames.min(BLOCK_FRAMES) as u32;
            match render_client.GetBuffer(sil_frames) {
                Ok(_) => {
                    if let Err(e) =
                        render_client.ReleaseBuffer(sil_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                    {
                        log::warn!("WASAPI render silence ReleaseBuffer failed ({device_id}): {e}");
                        if is_device_lost_error(&e) {
                            break;
                        }
                    } else {
                        rendered_ok = true;
                    }
                }
                Err(e) => {
                    log::warn!("WASAPI render silence GetBuffer failed ({device_id}): {e}");
                    if is_device_lost_error(&e) {
                        break;
                    }
                    if wait_stop_or_backoff(stop, stop_event, 5) {
                        break;
                    }
                }
            }
        }
    }

    let _ = client.Stop();
    rendered_ok
}
