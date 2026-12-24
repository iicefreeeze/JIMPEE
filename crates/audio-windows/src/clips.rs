use crate::com::ComGuard;
use crate::studio::check_studio_tools;
use audio_core::ClipsConfig;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const AUDIO_SR: u32 = 48_000;
const AUDIO_CH: usize = 2;
const BLOCK_FRAMES: usize = 480; // 10 ms @ 48 kHz
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;

#[derive(Debug, Clone)]
pub struct GpuEncoderInfo {
    pub codec: String,
    pub label: String,
    pub is_hardware: bool,
}

#[derive(Debug, Clone)]
pub struct SavedClipInfo {
    pub path: String,
    pub name: String,
    pub duration_sec: f32,
    pub size_bytes: u64,
    pub modified_epoch: u64,
    pub thumb_path: Option<String>,
    pub is_discord_compressed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ClipsRuntimeState {
    pub running: bool,
    pub buffered_seconds: f32,
    pub encoder_label: String,
    pub is_hardware_gpu: bool,
    pub last_error: String,
    pub last_saved_path: String,
}

static CACHED_GPU_ENCODER: OnceLock<GpuEncoderInfo> = OnceLock::new();

/// Default output folder for saved game clips (`%USERPROFILE%\Videos\JIMPEE Clips`).
pub fn clips_output_dir(custom_dir: &str) -> PathBuf {
    let p = if !custom_dir.trim().is_empty() {
        PathBuf::from(custom_dir.trim())
    } else if let Some(home) = std::env::var_os("USERPROFILE") {
        PathBuf::from(home).join("Videos").join("JIMPEE Clips")
    } else {
        PathBuf::from("clips")
    };
    let _ = fs::create_dir_all(&p);
    p
}

/// Rolling HLS replay segment folder (`%LOCALAPPDATA%\JIMPEE\clips_buffer`).
pub fn clips_buffer_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let p = base.join("JIMPEE").join("clips_buffer");
    let _ = fs::create_dir_all(&p);
    p
}

/// Thumbnail cache folder (`%LOCALAPPDATA%\JIMPEE\clips_thumbs`).
pub fn clips_thumbs_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let p = base.join("JIMPEE").join("clips_thumbs");
    let _ = fs::create_dir_all(&p);
    p
}

/// Probes available GPU hardware encoders (`h264_nvenc` -> `h264_amf` -> `h264_qsv` -> `libx264`).
pub fn detect_gpu_encoder() -> GpuEncoderInfo {
    CACHED_GPU_ENCODER
        .get_or_init(|| {
            let tools = check_studio_tools();
            let Some(ffmpeg) = tools.ffmpeg_path else {
                return GpuEncoderInfo {
                    codec: "libx264".into(),
                    label: "FFmpeg not installed".into(),
                    is_hardware: false,
                };
            };

            let candidates = [
                ("h264_nvenc", "NVIDIA NVENC GPU", true),
                ("h264_amf", "AMD AMF GPU", true),
                ("h264_qsv", "Intel QuickSync GPU", true),
            ];

            for (codec, label, hw) in candidates {
                let mut cmd = Command::new(&ffmpeg);
                cmd.args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=black:s=256x144:d=0.1",
                    "-frames:v",
                    "2",
                    "-c:v",
                    codec,
                    "-f",
                    "null",
                    "-",
                ]);
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    cmd.creation_flags(CREATE_NO_WINDOW);
                }
                if cmd.status().is_ok_and(|s| s.success()) {
                    return GpuEncoderInfo {
                        codec: codec.into(),
                        label: label.into(),
                        is_hardware: hw,
                    };
                }
            }

            GpuEncoderInfo {
                codec: "libx264".into(),
                label: "CPU x264 (Fallback)".into(),
                is_hardware: false,
            }
        })
        .clone()
}

fn quality_params(quality: &str) -> (u32, u32, u32) {
    match quality {
        "High" => (19, 16, 22),
        "Compact" => (27, 6, 9),
        _ => (23, 10, 14), // Balanced
    }
}

fn build_video_encoder_args(enc: &GpuEncoderInfo, fps: u32, quality: &str) -> Vec<String> {
    let (cq, mbps, max_mbps) = quality_params(quality);
    let gop = (fps * 2).to_string(); // exact 2-second keyframe alignment for clean HLS segments
    match enc.codec.as_str() {
        "h264_nvenc" => vec![
            "-c:v".into(),
            "h264_nvenc".into(),
            "-preset".into(),
            "p4".into(),
            "-tune".into(),
            "ll".into(),
            "-rc".into(),
            "vbr".into(),
            "-cq".into(),
            cq.to_string(),
            "-b:v".into(),
            format!("{mbps}M"),
            "-maxrate".into(),
            format!("{max_mbps}M"),
            "-g".into(),
            gop,
            "-forced-idr".into(),
            "1".into(),
            "-pix_fmt".into(),
            "nv12".into(),
        ],
        "h264_amf" => vec![
            "-c:v".into(),
            "h264_amf".into(),
            "-usage".into(),
            "ultralowlatency".into(),
            "-quality".into(),
            "balanced".into(),
            "-b:v".into(),
            format!("{mbps}M"),
            "-maxrate".into(),
            format!("{max_mbps}M"),
            "-g".into(),
            gop,
            "-pix_fmt".into(),
            "nv12".into(),
        ],
        "h264_qsv" => vec![
            "-c:v".into(),
            "h264_qsv".into(),
            "-preset".into(),
            "veryfast".into(),
            "-global_quality".into(),
            cq.to_string(),
            "-b:v".into(),
            format!("{mbps}M"),
            "-maxrate".into(),
            format!("{max_mbps}M"),
            "-g".into(),
            gop,
            "-pix_fmt".into(),
            "nv12".into(),
        ],
        _ => vec![
            "-c:v".into(),
            "libx264".into(),
            "-preset".into(),
            "ultrafast".into(),
            "-tune".into(),
            "zerolatency".into(),
            "-crf".into(),
            cq.to_string(),
            "-maxrate".into(),
            format!("{max_mbps}M"),
            "-bufsize".into(),
            format!("{}M", max_mbps * 2),
            "-g".into(),
            gop,
            "-pix_fmt".into(),
            "yuv420p".into(),
        ],
    }
}

// ============================================================================
// Pure-Rust WASAPI Dual Audio Capture (Desktop Loopback + Processed Mic APO)
// ============================================================================

#[cfg(windows)]
struct WasapiStreamCapture {
    client: windows::Win32::Media::Audio::IAudioClient,
    capture: windows::Win32::Media::Audio::IAudioCaptureClient,
}

#[cfg(windows)]
impl WasapiStreamCapture {
    fn open(is_loopback: bool, device_id: Option<&str>) -> Option<Self> {
        use windows::Win32::Media::Audio::{
            eCapture, eRender, IAudioCaptureClient, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
            AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
        };

        unsafe {
            let flow = if is_loopback { eRender } else { eCapture };
            let client = crate::devices::activate_or_default(device_id, flow)?;
            let fmt = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
                nChannels: AUDIO_CH as u16,
                nSamplesPerSec: AUDIO_SR,
                nAvgBytesPerSec: AUDIO_SR * (AUDIO_CH as u32) * 4,
                nBlockAlign: (AUDIO_CH * 4) as u16,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            let mut flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if is_loopback {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 500_000, 0, &fmt, None)
                .ok()?;
            let capture: IAudioCaptureClient = client.GetService().ok()?;
            client.Start().ok()?;
            Some(Self { client, capture })
        }
    }

    /// Returns false when the device was unplugged or reset and must be opened again.
    fn drain_into(&self, queue: &mut VecDeque<f32>, max_samples: usize) -> bool {
        use windows::Win32::Media::Audio::AUDCLNT_BUFFERFLAGS_SILENT;
        let mut alive = true;
        unsafe {
            loop {
                let pkt = match self.capture.GetNextPacketSize() {
                    Ok(n) if n > 0 => n,
                    Ok(_) => break,
                    Err(_) => {
                        alive = false;
                        break;
                    }
                };
                let mut data_ptr = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                if self
                    .capture
                    .GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None)
                    .is_err()
                {
                    alive = false;
                    break;
                }
                let n_samples = frames as usize * AUDIO_CH;
                if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                    for _ in 0..n_samples {
                        queue.push_back(0.0);
                    }
                } else {
                    let slice = std::slice::from_raw_parts(data_ptr as *const f32, n_samples);
                    queue.extend(slice.iter().copied());
                }
                let _ = self.capture.ReleaseBuffer(frames);
                if pkt == 0 {
                    break;
                }
            }
            // Prevent latency buildup if Windows bursts packets
            if queue.len() > max_samples {
                let drop_n = queue.len() - max_samples;
                queue.drain(..drop_n);
            }
        }
        alive
    }
}

#[cfg(windows)]
impl Drop for WasapiStreamCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

// ============================================================================
// Subtle Apple-style Two-Note Confirmation Chime when a Clip is Saved
// ============================================================================

pub fn play_clip_saved_chime(device_id: Option<String>) {
    let _ = thread::Builder::new()
        .name("jimpee-clip-chime".into())
        .spawn(move || {
            #[cfg(windows)]
            {
                use windows::core::PCWSTR;
                use windows::Win32::Media::Audio::{
                    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
                    MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    WAVEFORMATEX,
                };
                use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

                let _com = ComGuard::init_mta();
                unsafe {
                    let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(
                        &MMDeviceEnumerator,
                        None,
                        CLSCTX_ALL,
                    ) else {
                        return;
                    };
                    let device = if let Some(id) = device_id.as_deref() {
                        let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
                        enumerator
                            .GetDevice(PCWSTR(wide.as_ptr()))
                            .or_else(|_| enumerator.GetDefaultAudioEndpoint(eRender, eConsole))
                    } else {
                        enumerator.GetDefaultAudioEndpoint(eRender, eConsole)
                    };
                    let Ok(device) = device else { return };
                    let Ok(client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
                        return;
                    };
                    let fmt = WAVEFORMATEX {
                        wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
                        nChannels: 2,
                        nSamplesPerSec: AUDIO_SR,
                        nAvgBytesPerSec: AUDIO_SR * 8,
                        nBlockAlign: 8,
                        wBitsPerSample: 32,
                        cbSize: 0,
                    };
                    if client
                        .Initialize(
                            AUDCLNT_SHAREMODE_SHARED,
                            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                            2_000_000, // 200 ms buffer
                            0,
                            &fmt,
                            None,
                        )
                        .is_err()
                    {
                        return;
                    }
                    let Ok(buf_frames) = client.GetBufferSize() else { return };
                    let Ok(render) = client.GetService::<IAudioRenderClient>() else { return };

                    // Soft two-note chime: G5 (784 Hz, 70ms) -> C6 (1046.5 Hz, 110ms)
                    let total_frames = ((0.18 * AUDIO_SR as f32) as usize).min(buf_frames as usize);
                    let split = (0.07 * AUDIO_SR as f32) as usize;
                    if let Ok(ptr) = render.GetBuffer(total_frames as u32) {
                        let dst = std::slice::from_raw_parts_mut(ptr as *mut f32, total_frames * 2);
                        for i in 0..total_frames {
                            let (freq, local_i, local_len) = if i < split {
                                (783.99_f32, i, split)
                            } else {
                                (1046.50_f32, i - split, (total_frames - split).max(1))
                            };
                            let env = ((local_i as f32 / 240.0).min(1.0))
                                * (1.0 - (local_i as f32 / local_len as f32)).powf(1.4);
                            let s = 0.14
                                * env
                                * (2.0 * std::f32::consts::PI * freq * i as f32 / AUDIO_SR as f32)
                                    .sin();
                            dst[i * 2] = s;
                            dst[i * 2 + 1] = s;
                        }
                        let _ = render.ReleaseBuffer(total_frames as u32, 0);
                        let _ = client.Start();
                        thread::sleep(Duration::from_millis(210));
                        let _ = client.Stop();
                    }
                }
            }
            #[cfg(not(windows))]
            let _ = device_id;
        });
}

// ============================================================================
// GPU Instant Replay Manager (Zero-Bloat Rolling HLS Buffer)
// ============================================================================

struct RecorderShared {
    config: ClipsConfig,
    desktop_device_id: Option<String>,
    mic_device_id: Option<String>,
    running: bool,
    started_at: Option<Instant>,
    encoder: GpuEncoderInfo,
    last_error: String,
    last_saved_path: String,
}

pub struct ClipRecorder {
    shared: Arc<Mutex<RecorderShared>>,
    want_active: Arc<AtomicBool>,
    restart_req: Arc<AtomicBool>,
    reopen_audio: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ClipRecorder {
    pub fn new(
        initial_cfg: &ClipsConfig,
        desktop_device_id: Option<String>,
        mic_device_id: Option<String>,
    ) -> Self {
        let enc = detect_gpu_encoder();
        let want_active = Arc::new(AtomicBool::new(initial_cfg.enabled));
        let restart_req = Arc::new(AtomicBool::new(false));
        let reopen_audio = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(RecorderShared {
            config: initial_cfg.clone(),
            desktop_device_id,
            mic_device_id,
            running: false,
            started_at: None,
            encoder: enc,
            last_error: String::new(),
            last_saved_path: String::new(),
        }));

        let sh = shared.clone();
        let wa = want_active.clone();
        let rr = restart_req.clone();
        let ra = reopen_audio.clone();
        let sf = stop_flag.clone();

        let handle = thread::Builder::new()
            .name("jimpee-clip-replay".into())
            .spawn(move || run_replay_supervisor(sh, wa, rr, ra, sf))
            .ok();

        Self {
            shared,
            want_active,
            restart_req,
            reopen_audio,
            stop_flag,
            handle,
        }
    }

    pub fn update_config(
        &self,
        cfg: &ClipsConfig,
        desktop_device_id: Option<String>,
        mic_device_id: Option<String>,
        restart_if_running: bool,
    ) {
        {
            let mut sh = self.shared.lock();
            sh.config = cfg.clone();
            sh.desktop_device_id = desktop_device_id;
            sh.mic_device_id = mic_device_id;
        }
        self.want_active.store(cfg.enabled, Ordering::Relaxed);
        if restart_if_running {
            self.restart_req.store(true, Ordering::Relaxed);
        }
    }

    /// Opens the audio devices again (after one was plugged or unplugged) and keeps the replay buffer.
    pub fn reopen_audio(&self) {
        self.reopen_audio.store(true, Ordering::Relaxed);
    }

    pub fn runtime_state(&self) -> ClipsRuntimeState {
        let sh = self.shared.lock();
        let buffered_seconds = if sh.running {
            sh.started_at
                .map(|t| t.elapsed().as_secs_f32().min(sh.config.buffer_seconds as f32))
                .unwrap_or(0.0)
        } else {
            0.0
        };
        ClipsRuntimeState {
            running: sh.running,
            buffered_seconds,
            encoder_label: sh.encoder.label.clone(),
            is_hardware_gpu: sh.encoder.is_hardware,
            last_error: sh.last_error.clone(),
            last_saved_path: sh.last_saved_path.clone(),
        }
    }

    /// Snapshots the rolling GPU replay buffer into a permanent MP4 in < 0.3s (stream copy, zero re-encoding).
    pub fn save_replay(&self) -> Result<SavedClipInfo, String> {
        let (cfg, desktop_dev) = {
            let sh = self.shared.lock();
            if !sh.running {
                return Err("Instant Replay is off. Enable Instant Replay first.".into());
            }
            (sh.config.clone(), sh.desktop_device_id.clone())
        };

        let tools = check_studio_tools();
        let ffmpeg = tools
            .ffmpeg_path
            .ok_or_else(|| "FFmpeg not installed. Open Studio -> Install Tools first.".to_string())?;

        let buf_dir = clips_buffer_dir();
        let m3u8_path = buf_dir.join("buffer.m3u8");
        if !m3u8_path.exists() {
            return Err("Replay buffer is still warming up (wait ~3 seconds and try again).".into());
        }

        let m3u8_text = fs::read_to_string(&m3u8_path)
            .map_err(|e| format!("Could not read replay playlist: {e}"))?;
        let mut segs: Vec<String> = m3u8_text
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !l.starts_with('#') && l.ends_with(".ts"))
            .map(String::from)
            .collect();

        if segs.is_empty() {
            return Err("Replay buffer has no completed segments yet (wait ~2 seconds).".into());
        }

        // Keep at most the requested buffer duration (each segment = 2s)
        let max_segs = ((cfg.buffer_seconds.max(4) + 1) / 2) as usize;
        if segs.len() > max_segs {
            segs = segs[segs.len() - max_segs..].to_vec();
        }

        // Atomically snapshot segments before concat so FFmpeg's delete_segments cannot race us
        let stamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let snap_dir = buf_dir.join(format!("snap_{stamp_ms}"));
        fs::create_dir_all(&snap_dir).map_err(|e| format!("Failed to create snapshot dir: {e}"))?;

        let mut list_content = String::new();
        let mut copied = 0usize;
        for seg in &segs {
            let src = buf_dir.join(seg);
            let dst = snap_dir.join(seg);
            if src.exists() && fs::copy(&src, &dst).is_ok() {
                let escaped = dst.to_string_lossy().replace('\'', "'\\''");
                list_content.push_str(&format!("file '{escaped}'\n"));
                copied += 1;
            }
        }

        if copied == 0 {
            let _ = fs::remove_dir_all(&snap_dir);
            return Err("No valid replay segments were ready yet.".into());
        }

        let list_path = snap_dir.join("concat.txt");
        fs::write(&list_path, &list_content).map_err(|e| e.to_string())?;

        let out_dir = clips_output_dir(&cfg.output_dir);
        let ts_label = format_local_timestamp();
        let out_mp4 = out_dir.join(format!("JIMPEE_Clip_{ts_label}.mp4"));

        let mut cmd = Command::new(&ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            &list_path.to_string_lossy(),
            "-c",
            "copy",
            "-movflags",
            "+faststart",
            &out_mp4.to_string_lossy(),
        ]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let out = cmd
            .output()
            .map_err(|e| format!("FFmpeg replay stitch failed: {e}"))?;
        let _ = fs::remove_dir_all(&snap_dir);

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                "Failed to save replay clip.".into()
            } else {
                stderr
            });
        }

        if cfg.save_sound {
            play_clip_saved_chime(desktop_dev);
        }

        let info = inspect_clip_file(&out_mp4, true);
        self.shared.lock().last_saved_path = info.path.clone();
        Ok(info)
    }

    pub fn signal_stop(&self) {
        self.want_active.store(false, Ordering::Relaxed);
        self.stop_flag.store(true, Ordering::Relaxed);
    }
}

impl Drop for ClipRecorder {
    fn drop(&mut self) {
        self.signal_stop();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn cleanup_buffer_dir(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_file() {
                let _ = fs::remove_file(&p);
            } else if p.is_dir() {
                let _ = fs::remove_dir_all(&p);
            }
        }
    }
}

fn spawn_ffmpeg_replay(
    ffmpeg: &Path,
    enc: &GpuEncoderInfo,
    cfg: &ClipsConfig,
    buf_dir: &Path,
) -> Result<Child, String> {
    cleanup_buffer_dir(buf_dir);
    let fps = if cfg.fps <= 30 { 30 } else { 60 };
    let seg_count = ((cfg.buffer_seconds.max(10) + 1) / 2) + 2; // +2 segments safety margin
    let vf = match cfg.max_height {
        720 => "hwdownload,format=bgra,scale=-2:'min(720,ih)'",
        1080 => "hwdownload,format=bgra,scale=-2:'min(1080,ih)'",
        _ => "hwdownload,format=bgra",
    };

    let m3u8 = buf_dir.join("buffer.m3u8");
    let seg_pattern = buf_dir.join("seg_%05d.ts");

    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        &format!("ddagrab=framerate={fps}:draw_mouse=1"),
        "-f",
        "s16le",
        "-ar",
        &AUDIO_SR.to_string(),
        "-ac",
        &AUDIO_CH.to_string(),
        "-i",
        "pipe:0",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-vf",
        vf,
    ]);
    cmd.args(build_video_encoder_args(enc, fps, &cfg.quality));
    cmd.args([
        "-c:a",
        "aac",
        "-b:a",
        "192k",
        "-f",
        "hls",
        "-hls_time",
        "2",
        "-hls_list_size",
        &seg_count.to_string(),
        "-hls_flags",
        "delete_segments+temp_file",
        "-hls_segment_filename",
        &seg_pattern.to_string_lossy(),
        &m3u8.to_string_lossy(),
    ]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    cmd.spawn()
        .map_err(|e| format!("Failed to start GPU clip recorder: {e}"))
}

fn run_replay_supervisor(
    shared: Arc<Mutex<RecorderShared>>,
    want_active: Arc<AtomicBool>,
    restart_req: Arc<AtomicBool>,
    reopen_audio: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
) {
    let _com = ComGuard::init_mta();

    while !stop_flag.load(Ordering::Relaxed) {
        if !want_active.load(Ordering::Relaxed) {
            {
                let mut sh = shared.lock();
                sh.running = false;
                sh.started_at = None;
            }
            thread::sleep(Duration::from_millis(80));
            continue;
        }

        restart_req.store(false, Ordering::Relaxed);
        let tools = check_studio_tools();
        let Some(ffmpeg) = tools.ffmpeg_path else {
            {
                let mut sh = shared.lock();
                sh.running = false;
                sh.last_error = "FFmpeg is required for Instant Replay (install in Studio tab).".into();
            }
            want_active.store(false, Ordering::Relaxed);
            continue;
        };

        let (cfg, desktop_dev, mic_dev, enc) = {
            let sh = shared.lock();
            (
                sh.config.clone(),
                sh.desktop_device_id.clone(),
                sh.mic_device_id.clone(),
                sh.encoder.clone(),
            )
        };
        let buf_dir = clips_buffer_dir();

        let mut child = match spawn_ffmpeg_replay(&ffmpeg, &enc, &cfg, &buf_dir) {
            Ok(c) => c,
            Err(e) => {
                shared.lock().last_error = e;
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };

        let mut stdin = match child.stdin.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                continue;
            }
        };

        {
            let mut sh = shared.lock();
            sh.running = true;
            sh.started_at = Some(Instant::now());
            sh.last_error.clear();
        }

        #[cfg(windows)]
        let (mut desktop_cap, mut mic_cap): (
            Option<WasapiStreamCapture>,
            Option<WasapiStreamCapture>,
        ) = (None, None);
        #[cfg(windows)]
        let mut next_open = Instant::now();
        #[cfg(not(windows))]
        let _ = (desktop_dev, mic_dev, &reopen_audio);

        let mut desk_q: VecDeque<f32> = VecDeque::with_capacity(BLOCK_FRAMES * AUDIO_CH * 8);
        let mut mic_q: VecDeque<f32> = VecDeque::with_capacity(BLOCK_FRAMES * AUDIO_CH * 8);
        let max_q = BLOCK_FRAMES * AUDIO_CH * 10; // cap 100 ms max audio queue
        let mut pcm_bytes = vec![0u8; BLOCK_FRAMES * AUDIO_CH * 2];

        let mut next_tick = Instant::now();
        let mut pipe_ok = true;

        while !stop_flag.load(Ordering::Relaxed)
            && want_active.load(Ordering::Relaxed)
            && !restart_req.load(Ordering::Relaxed)
            && pipe_ok
        {
            #[cfg_attr(not(windows), allow(unused_mut))]
            let mut now = Instant::now();
            if now < next_tick {
                let rem = next_tick - now;
                thread::sleep(rem.min(Duration::from_millis(5)));
                continue;
            }

            let (desk_vol, mic_vol, use_desk, use_mic) = {
                let sh = shared.lock();
                (
                    sh.config.desktop_volume.clamp(0.0, 1.5),
                    sh.config.mic_volume.clamp(0.0, 1.5),
                    sh.config.capture_desktop_audio,
                    sh.config.capture_mic_audio,
                )
            };

            #[cfg_attr(not(windows), allow(unused_mut))]
            let mut max_blocks = 4usize;
            #[cfg(windows)]
            {
                if reopen_audio.swap(false, Ordering::Relaxed) {
                    desktop_cap = None;
                    mic_cap = None;
                    next_open = now;
                }
                if now >= next_open {
                    next_open = now + Duration::from_secs(1);
                    if cfg.capture_desktop_audio && desktop_cap.is_none() {
                        desktop_cap = WasapiStreamCapture::open(true, desktop_dev.as_deref());
                    }
                    if cfg.capture_mic_audio && mic_cap.is_none() {
                        mic_cap = WasapiStreamCapture::open(false, mic_dev.as_deref());
                    }
                    // Fill the time spent opening devices, or sound would drift from the video.
                    max_blocks += (now.elapsed().as_millis() / 10) as usize;
                    now = Instant::now();
                }
            }

            // Drift-free 10ms catch-up (up to 4 blocks) keeps A/V locked on Windows' 15.6ms timer
            for _ in 0..max_blocks {
                if next_tick > now {
                    break;
                }
                #[cfg(windows)]
                {
                    if desktop_cap.as_ref().is_some_and(|d| !d.drain_into(&mut desk_q, max_q)) {
                        desktop_cap = None;
                    }
                    if mic_cap.as_ref().is_some_and(|m| !m.drain_into(&mut mic_q, max_q)) {
                        mic_cap = None;
                    }
                }

                let n_samples = BLOCK_FRAMES * AUDIO_CH;
                for i in 0..n_samples {
                    let ds = if use_desk {
                        desk_q.pop_front().unwrap_or(0.0) * desk_vol
                    } else {
                        let _ = desk_q.pop_front();
                        0.0
                    };
                    let ms = if use_mic {
                        mic_q.pop_front().unwrap_or(0.0) * mic_vol
                    } else {
                        let _ = mic_q.pop_front();
                        0.0
                    };
                    let mixed = (ds + ms).clamp(-1.0, 1.0);
                    let s16 = (mixed * 32767.0) as i16;
                    let le = s16.to_le_bytes();
                    pcm_bytes[i * 2] = le[0];
                    pcm_bytes[i * 2 + 1] = le[1];
                }

                if stdin.write_all(&pcm_bytes).is_err() {
                    pipe_ok = false;
                    break;
                }
                next_tick += Duration::from_millis(10);
            }

            if next_tick + Duration::from_millis(60) < now {
                next_tick = now + Duration::from_millis(10);
            }
            thread::sleep(Duration::from_millis(4));
        }

        // Clean shutdown of FFmpeg process (closing stdin signals EOF cleanly)
        drop(stdin);
        let wait_start = Instant::now();
        let mut exited = false;
        while wait_start.elapsed() < Duration::from_millis(600) {
            if matches!(child.try_wait(), Ok(Some(_))) {
                exited = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
        }

        {
            let mut sh = shared.lock();
            sh.running = false;
            sh.started_at = None;
        }

        if !pipe_ok && want_active.load(Ordering::Relaxed) && !stop_flag.load(Ordering::Relaxed) {
            // Brief backoff on display mode / fullscreen switch before auto-restarting capture
            thread::sleep(Duration::from_millis(500));
        }
    }

    cleanup_buffer_dir(&clips_buffer_dir());
}

// ============================================================================
// Clip Gallery, Thumbnails & 1-Click Discord (< 10 MB) GPU Compressor
// ============================================================================

fn format_local_timestamp() -> String {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if let Ok(out) = Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", "Get-Date -Format 'yyyyMMdd_HHmmss'"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if s.len() >= 14 {
                return s;
            }
        }
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{secs}")
}

fn probe_duration_sec(path: &Path) -> f32 {
    let tools = check_studio_tools();
    let Some(ffmpeg) = tools.ffmpeg_path else {
        return 0.0;
    };
    let ffprobe = ffmpeg
        .parent()
        .map(|d| d.join("ffprobe.exe"))
        .filter(|p| p.exists());
    let Some(ffprobe) = ffprobe else {
        return 0.0;
    };
    let mut cmd = Command::new(ffprobe);
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
        &path.to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<f32>().ok())
        .unwrap_or(0.0)
}

pub fn ensure_clip_thumbnail(mp4_path: &Path, duration_sec: f32) -> Option<String> {
    let stem = mp4_path.file_stem()?.to_str()?;
    let thumb = clips_thumbs_dir().join(format!("{stem}.png"));
    if thumb.exists() {
        return Some(thumb.to_string_lossy().to_string());
    }
    let tools = check_studio_tools();
    let ffmpeg = tools.ffmpeg_path?;
    let seek = (duration_sec * 0.25).clamp(0.0, 5.0);
    let mut cmd = Command::new(&ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-ss",
        &format!("{seek:.2}"),
        "-i",
        &mp4_path.to_string_lossy(),
        "-frames:v",
        "1",
        "-vf",
        "scale=320:180:force_original_aspect_ratio=decrease,pad=320:180:(ow-iw)/2:(oh-ih)/2:color=#111318",
        &thumb.to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if cmd.status().is_ok_and(|s| s.success()) && thumb.exists() {
        Some(thumb.to_string_lossy().to_string())
    } else {
        None
    }
}

fn inspect_clip_file(path: &Path, generate_thumb: bool) -> SavedClipInfo {
    let meta = fs::metadata(path).ok();
    let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let modified_epoch = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Clip")
        .to_string();
    let duration_sec = probe_duration_sec(path);
    let thumb_path = if generate_thumb {
        ensure_clip_thumbnail(path, duration_sec)
    } else {
        let cand = clips_thumbs_dir().join(format!("{name}.png"));
        if cand.exists() {
            Some(cand.to_string_lossy().to_string())
        } else {
            ensure_clip_thumbnail(path, duration_sec)
        }
    };
    let is_discord_compressed = name.to_lowercase().ends_with("_discord");

    SavedClipInfo {
        path: path.to_string_lossy().to_string(),
        name,
        duration_sec,
        size_bytes,
        modified_epoch,
        thumb_path,
        is_discord_compressed,
    }
}

/// Lists all saved `.mp4` clips in the Clips folder, newest first, with auto-generated thumbnails.
pub fn list_saved_clips(custom_dir: &str) -> Vec<SavedClipInfo> {
    let dir = clips_output_dir(custom_dir);
    let mut files: Vec<(u64, PathBuf)> = fs::read_dir(&dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
        })
        .map(|p| {
            let m = fs::metadata(&p)
                .and_then(|md| md.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            (m, p)
        })
        .collect();

    files.sort_by(|a, b| b.0.cmp(&a.0));
    files
        .into_iter()
        .take(40)
        .map(|(_, p)| inspect_clip_file(&p, false))
        .collect()
}

/// Compresses any clip cleanly under `max_mb` (default 10 MB for Discord free tier!) using GPU hardware encoding.
pub fn compress_clip_for_discord(src_path: &str, max_mb: f32) -> Result<SavedClipInfo, String> {
    let src = Path::new(src_path);
    if !src.exists() {
        return Err("Clip file not found.".into());
    }
    let tools = check_studio_tools();
    let ffmpeg = tools
        .ffmpeg_path
        .ok_or_else(|| "FFmpeg not installed yet.".to_string())?;

    let dur = probe_duration_sec(src).max(1.0);
    // Reserve 0.85 MiB safety headroom for MP4 muxing & VBR peaks so output is strictly < max_mb
    let target_mib = (max_mb - 0.85).max(1.5);
    let audio_kbps: f32 = if dur > 90.0 { 64.0 } else { 96.0 };
    let total_kbps = (target_mib * 8192.0) / dur;
    let video_kbps = (total_kbps - audio_kbps).clamp(320.0, 8000.0) as u32;
    let max_kbps = ((video_kbps as f32) * 1.15) as u32;
    let buf_kbps = video_kbps;

    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip")
        .trim_end_matches("_discord");
    let out_path = src
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{stem}_discord.mp4"));

    let enc = detect_gpu_encoder();
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i", src_path]);
    if video_kbps < 1600 || dur > 45.0 {
        cmd.args(["-vf", "scale=-2:'min(720,ih)'"]);
    }
    match enc.codec.as_str() {
        "h264_nvenc" => {
            cmd.args([
                "-c:v", "h264_nvenc", "-preset", "p5", "-rc", "vbr", "-cq", "26",
                "-b:v", &format!("{video_kbps}k"),
                "-maxrate", &format!("{max_kbps}k"),
                "-bufsize", &format!("{buf_kbps}k"),
                "-pix_fmt", "yuv420p",
            ]);
        }
        "h264_amf" => {
            cmd.args([
                "-c:v", "h264_amf", "-rc", "cbr",
                "-b:v", &format!("{video_kbps}k"),
                "-maxrate", &format!("{max_kbps}k"),
                "-bufsize", &format!("{buf_kbps}k"),
                "-pix_fmt", "yuv420p",
            ]);
        }
        "h264_qsv" => {
            cmd.args([
                "-c:v", "h264_qsv",
                "-b:v", &format!("{video_kbps}k"),
                "-maxrate", &format!("{max_kbps}k"),
                "-bufsize", &format!("{buf_kbps}k"),
                "-pix_fmt", "yuv420p",
            ]);
        }
        _ => {
            cmd.args([
                "-c:v", "libx264", "-preset", "veryfast",
                "-b:v", &format!("{video_kbps}k"),
                "-maxrate", &format!("{max_kbps}k"),
                "-bufsize", &format!("{buf_kbps}k"),
                "-pix_fmt", "yuv420p",
            ]);
        }
    }
    cmd.args([
        "-c:a",
        "aac",
        "-b:a",
        &format!("{}k", audio_kbps as u32),
        "-movflags",
        "+faststart",
        &out_path.to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = cmd
        .output()
        .map_err(|e| format!("Discord compression failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "FFmpeg Discord compression failed.".into()
        } else {
            err
        });
    }

    Ok(inspect_clip_file(&out_path, true))
}

pub fn open_clip_in_player(path: &str) {
    #[cfg(windows)]
    {
        let _ = Command::new("explorer.exe").arg(path).spawn();
    }
    #[cfg(not(windows))]
    let _ = path;
}

pub fn reveal_clip_in_explorer(path: &str) {
    #[cfg(windows)]
    {
        let _ = Command::new("explorer.exe")
            .args([&format!("/select,{path}")])
            .spawn();
    }
    #[cfg(not(windows))]
    let _ = path;
}

pub fn delete_clip_file(path: &str) -> Result<(), String> {
    let p = Path::new(path);
    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
        let thumb = clips_thumbs_dir().join(format!("{stem}.png"));
        let _ = fs::remove_file(thumb);
    }
    fs::remove_file(p).map_err(|e| format!("Could not delete clip: {e}"))
}

// ============================================================================
// Clip Video Editor Backend (Filmstrip, Live Preview Player & Discord Tiers)
// ============================================================================

pub const PREVIEW_W: u32 = 640;
pub const PREVIEW_H: u32 = 360;
pub const FILMSTRIP_W: u32 = 160;
pub const FILMSTRIP_H: u32 = 90;
pub const FILMSTRIP_COUNT: usize = 12;

/// Official Discord upload size tiers (Free 10 MB / 20 MB, Nitro Basic / Boost L2 50 MB,
/// Boost L3 100 MB, Full Nitro 500 MB / Max Quality).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordTier {
    Free10Mb,
    Free20Mb,
    NitroBasic50Mb,
    Boost100Mb,
    NitroOriginal,
}

impl DiscordTier {
    pub const ALL: [DiscordTier; 5] = [
        DiscordTier::Free10Mb,
        DiscordTier::Free20Mb,
        DiscordTier::NitroBasic50Mb,
        DiscordTier::Boost100Mb,
        DiscordTier::NitroOriginal,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DiscordTier::Free10Mb => "10 MB",
            DiscordTier::Free20Mb => "20 MB",
            DiscordTier::NitroBasic50Mb => "50 MB",
            DiscordTier::Boost100Mb => "100 MB",
            DiscordTier::NitroOriginal => "500 MB / Max",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            DiscordTier::Free10Mb => "Discord Free (Classic)",
            DiscordTier::Free20Mb => "Discord Free (20 MB)",
            DiscordTier::NitroBasic50Mb => "Nitro Basic / Boost Lv.2",
            DiscordTier::Boost100Mb => "Server Boost Lv.3",
            DiscordTier::NitroOriginal => "Full Nitro (High Quality)",
        }
    }

    pub fn limit_mb(self) -> f32 {
        match self {
            DiscordTier::Free10Mb => 10.0,
            DiscordTier::Free20Mb => 20.0,
            DiscordTier::NitroBasic50Mb => 50.0,
            DiscordTier::Boost100Mb => 100.0,
            DiscordTier::NitroOriginal => 500.0,
        }
    }

    pub fn target_mib(self) -> f32 {
        match self {
            DiscordTier::Free10Mb => 9.1,
            DiscordTier::Free20Mb => 18.4,
            DiscordTier::NitroBasic50Mb => 46.5,
            DiscordTier::Boost100Mb => 94.0,
            DiscordTier::NitroOriginal => 480.0,
        }
    }

    pub fn file_suffix(self) -> &'static str {
        match self {
            DiscordTier::Free10Mb => "discord_10mb",
            DiscordTier::Free20Mb => "discord_20mb",
            DiscordTier::NitroBasic50Mb => "discord_50mb",
            DiscordTier::Boost100Mb => "discord_100mb",
            DiscordTier::NitroOriginal => "discord_hq",
        }
    }

    /// Computes estimated video resolution & bitrate summary for a trimmed duration.
    pub fn estimate_summary(self, duration_sec: f32) -> String {
        let dur = duration_sec.max(0.5);
        if self == DiscordTier::NitroOriginal {
            return format!("{dur:.1}s · 1080p60 High Quality (NVENC)");
        }
        let audio_kbps = if dur > 90.0 { 64.0 } else { 128.0 };
        let v_kbps = ((self.target_mib() * 8192.0) / dur - audio_kbps).clamp(320.0, 14_000.0);
        let res = if v_kbps < 900.0 {
            "480p"
        } else if v_kbps < 2200.0 {
            "720p"
        } else {
            "1080p"
        };
        format!("{dur:.1}s · {res} · ~{:.1} Mbps (< {})", v_kbps / 1000.0, self.label())
    }
}

#[derive(Debug, Clone)]
pub struct RgbFrame {
    pub width: u32,
    pub height: u32,
    pub time_sec: f32,
    pub rgb: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ClipEditorMedia {
    pub path: String,
    pub name: String,
    pub duration_sec: f32,
    pub size_bytes: u64,
    pub filmstrip: Vec<RgbFrame>,
    pub initial_preview: Option<RgbFrame>,
    pub audio_samples_48k: Arc<Vec<f32>>,
}

/// Loads a clip into the Clips Video Editor: extracts 12 filmstrip thumbnails in one fast GPU/FFmpeg pass,
/// fetches the first 640×360 preview frame, and decodes the clip's audio for synchronized playback.
pub fn load_clip_for_editor(mp4_path: &str) -> Result<ClipEditorMedia, String> {
    let p = Path::new(mp4_path);
    if !p.exists() {
        return Err("Clip file not found.".into());
    }
    let tools = check_studio_tools();
    let ffmpeg = tools
        .ffmpeg_path
        .ok_or_else(|| "FFmpeg not installed yet.".to_string())?;

    let size_bytes = fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let name = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Clip")
        .to_string();
    let duration_sec = probe_duration_sec(p).max(0.5);

    // 1. Extract FILMSTRIP_COUNT evenly-spaced 160x90 RGB24 frames in ONE fast FFmpeg invocation
    let fps = (FILMSTRIP_COUNT as f32 / duration_sec).clamp(0.05, 30.0);
    let vf = format!(
        "fps={fps:.4},scale={FILMSTRIP_W}:{FILMSTRIP_H}:force_original_aspect_ratio=decrease,pad={FILMSTRIP_W}:{FILMSTRIP_H}:(ow-iw)/2:(oh-ih)/2:color=#0E1016"
    );
    let mut cmd = Command::new(&ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        mp4_path,
        "-vf",
        &vf,
        "-frames:v",
        &FILMSTRIP_COUNT.to_string(),
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "pipe:1",
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut filmstrip = Vec::new();
    let frame_bytes = (FILMSTRIP_W * FILMSTRIP_H * 3) as usize;
    if let Ok(out) = cmd.output() {
        if out.status.success() {
            let count = out.stdout.len() / frame_bytes;
            for i in 0..count.min(FILMSTRIP_COUNT) {
                let start = i * frame_bytes;
                let rgb = out.stdout[start..start + frame_bytes].to_vec();
                let t = if count > 1 {
                    (i as f32 / (count - 1) as f32) * duration_sec
                } else {
                    0.0
                };
                filmstrip.push(RgbFrame {
                    width: FILMSTRIP_W,
                    height: FILMSTRIP_H,
                    time_sec: t,
                    rgb,
                });
            }
        }
    }

    // 2. First crisp 640x360 preview frame
    let initial_preview = extract_preview_frame_rgb(mp4_path, 0.0).ok();

    // 3. Extract 48 kHz mono audio for synchronized preview playback
    let audio_samples_48k = match crate::studio::load_local_media(mp4_path) {
        Ok(m) => m.samples_48k,
        Err(_) => Arc::new(Vec::new()),
    };

    Ok(ClipEditorMedia {
        path: mp4_path.to_string(),
        name,
        duration_sec,
        size_bytes,
        filmstrip,
        initial_preview,
        audio_samples_48k,
    })
}

/// Fast single-frame seek: extracts one crisp 640×360 RGB24 preview frame at `time_sec` (~40 ms).
pub fn extract_preview_frame_rgb(mp4_path: &str, time_sec: f32) -> Result<RgbFrame, String> {
    let tools = check_studio_tools();
    let ffmpeg = tools
        .ffmpeg_path
        .ok_or_else(|| "FFmpeg not installed.".to_string())?;

    let vf = format!(
        "scale={PREVIEW_W}:{PREVIEW_H}:force_original_aspect_ratio=decrease,pad={PREVIEW_W}:{PREVIEW_H}:(ow-iw)/2:(oh-ih)/2:color=#0D0F14"
    );
    let mut cmd = Command::new(&ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-ss",
        &format!("{:.3}", time_sec.max(0.0)),
        "-i",
        mp4_path,
        "-frames:v",
        "1",
        "-vf",
        &vf,
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "pipe:1",
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = cmd.output().map_err(|e| format!("Preview frame seek failed: {e}"))?;
    let expected = (PREVIEW_W * PREVIEW_H * 3) as usize;
    if !out.status.success() || out.stdout.len() < expected {
        return Err("Could not decode preview frame.".into());
    }
    Ok(RgbFrame {
        width: PREVIEW_W,
        height: PREVIEW_H,
        time_sec,
        rgb: out.stdout[..expected].to_vec(),
    })
}

// ============================================================================
// Real-Time Clip Video Preview Streamer (30 FPS 640×360 RGB24 over FFmpeg pipe)
// ============================================================================

struct VideoPlaySlot {
    latest_frame: Option<RgbFrame>,
    frame_seq: u64,
    playing: bool,
    playhead_sec: f32,
}

pub struct ClipVideoPlayer {
    slot: Arc<Mutex<VideoPlaySlot>>,
    stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ClipVideoPlayer {
    pub fn start(mp4_path: String, start_sec: f32, end_sec: f32) -> Self {
        let slot = Arc::new(Mutex::new(VideoPlaySlot {
            latest_frame: None,
            frame_seq: 0,
            playing: true,
            playhead_sec: start_sec,
        }));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let sl = slot.clone();
        let st = stop_flag.clone();

        let handle = thread::Builder::new()
            .name("jimpee-clip-video-play".into())
            .spawn(move || run_video_preview_stream(mp4_path, start_sec, end_sec, sl, st))
            .ok();

        Self {
            slot,
            stop_flag,
            handle,
        }
    }

    pub fn poll_frame(&self, last_seq: &mut u64) -> (bool, f32, Option<RgbFrame>) {
        let sl = self.slot.lock();
        let frame = if sl.frame_seq != *last_seq {
            *last_seq = sl.frame_seq;
            sl.latest_frame.clone()
        } else {
            None
        };
        (sl.playing, sl.playhead_sec, frame)
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        self.slot.lock().playing = false;
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ClipVideoPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_video_preview_stream(
    mp4_path: String,
    start_sec: f32,
    end_sec: f32,
    slot: Arc<Mutex<VideoPlaySlot>>,
    stop: Arc<AtomicBool>,
) {
    use std::io::Read;

    let Some(ffmpeg) = check_studio_tools().ffmpeg_path else {
        slot.lock().playing = false;
        return;
    };
    let dur = (end_sec - start_sec).max(0.1);
    let fps = 30.0_f32;
    let vf = format!(
        "scale={PREVIEW_W}:{PREVIEW_H}:force_original_aspect_ratio=decrease,pad={PREVIEW_W}:{PREVIEW_H}:(ow-iw)/2:(oh-ih)/2:color=#0D0F14"
    );

    let mut cmd = Command::new(&ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-ss",
        &format!("{:.3}", start_sec.max(0.0)),
        "-t",
        &format!("{:.3}", dur),
        "-i",
        &mp4_path,
        "-vf",
        &vf,
        "-r",
        "30",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "pipe:1",
    ]);
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let Ok(mut child) = cmd.spawn() else {
        slot.lock().playing = false;
        return;
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        slot.lock().playing = false;
        return;
    };

    let frame_bytes = (PREVIEW_W * PREVIEW_H * 3) as usize;
    let mut buf = vec![0u8; frame_bytes];
    let t0 = Instant::now();
    let mut idx = 0u64;

    while !stop.load(Ordering::Relaxed) {
        if stdout.read_exact(&mut buf).is_err() {
            break;
        }
        let target_elapsed = Duration::from_secs_f32(idx as f32 / fps);
        let now_elapsed = t0.elapsed();
        if target_elapsed > now_elapsed {
            let mut rem = target_elapsed - now_elapsed;
            while rem > Duration::ZERO && !stop.load(Ordering::Relaxed) {
                let step = rem.min(Duration::from_millis(12));
                thread::sleep(step);
                rem = rem.saturating_sub(step);
            }
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let playhead = (start_sec + idx as f32 / fps).min(end_sec);
        {
            let mut sl = slot.lock();
            sl.latest_frame = Some(RgbFrame {
                width: PREVIEW_W,
                height: PREVIEW_H,
                time_sec: playhead,
                rgb: buf.clone(),
            });
            sl.frame_seq = sl.frame_seq.wrapping_add(1);
            sl.playhead_sec = playhead;
        }
        idx += 1;
    }

    let _ = child.kill();
    let _ = child.wait();
    slot.lock().playing = false;
}

/// Trims `start_sec .. end_sec` AND GPU-compresses cleanly under the chosen `DiscordTier`
/// (10 MB, 20 MB, 50 MB, 100 MB, or 500 MB / High Quality), returning the ready-to-drop MP4 info.
pub fn export_clip_for_discord_tier(
    src_path: &str,
    start_sec: f32,
    end_sec: f32,
    tier: DiscordTier,
) -> Result<SavedClipInfo, String> {
    let src = Path::new(src_path);
    if !src.exists() {
        return Err("Clip file not found.".into());
    }
    let tools = check_studio_tools();
    let ffmpeg = tools
        .ffmpeg_path
        .ok_or_else(|| "FFmpeg not installed yet.".to_string())?;

    let total_dur = probe_duration_sec(src).max(0.5);
    let s0 = start_sec.clamp(0.0, (total_dur - 0.2).max(0.0));
    let s1 = end_sec.clamp(s0 + 0.2, total_dur);
    let dur = (s1 - s0).max(0.2);

    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() % 10_000)
        .unwrap_or(0);
    let out_path = src
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{stem}_{}_{stamp}.mp4", tier.file_suffix()));

    let enc = detect_gpu_encoder();
    let mut cmd = Command::new(&ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-ss",
        &format!("{s0:.3}"),
        "-t",
        &format!("{dur:.3}"),
        "-i",
        src_path,
    ]);

    if tier == DiscordTier::NitroOriginal {
        // High quality trim with GPU hardware encoding (no downscaling)
        match enc.codec.as_str() {
            "h264_nvenc" => {
                cmd.args([
                    "-c:v", "h264_nvenc", "-preset", "p5", "-rc", "vbr", "-cq", "19",
                    "-b:v", "14M", "-maxrate", "20M", "-pix_fmt", "yuv420p",
                ]);
            }
            "h264_amf" => {
                cmd.args(["-c:v", "h264_amf", "-b:v", "14M", "-pix_fmt", "yuv420p"]);
            }
            "h264_qsv" => {
                cmd.args(["-c:v", "h264_qsv", "-global_quality", "20", "-pix_fmt", "yuv420p"]);
            }
            _ => {
                cmd.args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "19", "-pix_fmt", "yuv420p"]);
            }
        }
        cmd.args(["-c:a", "aac", "-b:a", "192k"]);
    } else {
        let target_mib = tier.target_mib();
        let audio_kbps: f32 = if dur > 90.0 { 64.0 } else if target_mib >= 40.0 { 128.0 } else { 96.0 };
        let total_kbps = (target_mib * 8192.0) / dur;
        let video_kbps = (total_kbps - audio_kbps).clamp(320.0, 14_000.0) as u32;
        let max_kbps = ((video_kbps as f32) * 1.12) as u32;
        let buf_kbps = video_kbps;

        if video_kbps < 900 {
            cmd.args(["-vf", "scale=-2:'min(480,ih)'"]);
        } else if video_kbps < 2200 {
            cmd.args(["-vf", "scale=-2:'min(720,ih)'"]);
        }

        match enc.codec.as_str() {
            "h264_nvenc" => {
                cmd.args([
                    "-c:v", "h264_nvenc", "-preset", "p5", "-rc", "vbr", "-cq", "24",
                    "-b:v", &format!("{video_kbps}k"),
                    "-maxrate", &format!("{max_kbps}k"),
                    "-bufsize", &format!("{buf_kbps}k"),
                    "-pix_fmt", "yuv420p",
                ]);
            }
            "h264_amf" => {
                cmd.args([
                    "-c:v", "h264_amf",
                    "-b:v", &format!("{video_kbps}k"),
                    "-maxrate", &format!("{max_kbps}k"),
                    "-bufsize", &format!("{buf_kbps}k"),
                    "-pix_fmt", "yuv420p",
                ]);
            }
            "h264_qsv" => {
                cmd.args([
                    "-c:v", "h264_qsv",
                    "-b:v", &format!("{video_kbps}k"),
                    "-maxrate", &format!("{max_kbps}k"),
                    "-bufsize", &format!("{buf_kbps}k"),
                    "-pix_fmt", "yuv420p",
                ]);
            }
            _ => {
                cmd.args([
                    "-c:v", "libx264", "-preset", "veryfast",
                    "-b:v", &format!("{video_kbps}k"),
                    "-maxrate", &format!("{max_kbps}k"),
                    "-bufsize", &format!("{buf_kbps}k"),
                    "-pix_fmt", "yuv420p",
                ]);
            }
        }
        cmd.args(["-c:a", "aac", "-b:a", &format!("{}k", audio_kbps as u32)]);
    }

    cmd.args(["-movflags", "+faststart", &out_path.to_string_lossy()]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = cmd
        .output()
        .map_err(|e| format!("Clip export failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "FFmpeg clip export failed.".into()
        } else {
            err
        });
    }

    let mut info = inspect_clip_file(&out_path, true);
    info.is_discord_compressed = true;
    Ok(info)
}
