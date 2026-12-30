use crate::clips_buffer::{FragmentParser, ReplayBuffer, ReplaySnapshot};
use crate::clips_game_watch::{GameFollower, GameProbe, SystemGameProbe};
use crate::clips_overlay::ActiveGameInfo;
use crate::clips_screen::{primary_monitor, MonitorId, Screen};
use crate::com::ComGuard;
use crate::hotkeys::ClipHotkeyGate;
use crate::studio::{
    assign_child_to_kill_job, check_studio_tools, clamp_trim_range, find_ffprobe_path,
    next_unique_id, run_cmd_output_in_job, run_cmd_output_in_job_with_input,
    terminate_process_by_pid, TempFileGuard,
};
use audio_core::{ClipsConfig, ReplayMode};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const AUDIO_SR: u32 = 48_000;
const AUDIO_CH: usize = 2;
const BLOCK_FRAMES: usize = 1920; // 40 ms @ 48 kHz (4x fewer wakeups & pipe writes vs 10 ms)
const BLOCK_MS: u64 = 40;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
const STDERR_RING_CAP: usize = 4096;
const META_CACHE_MAX_ENTRIES: usize = 256;

#[derive(Debug, Clone)]
pub struct GpuEncoderInfo {
    pub codec: String,
    pub label: String,
    pub is_hardware: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturePipelineMode {
    ZeroCopyPrimary,
    ZeroCopyAlt,
    GpuCompat,
    CpuFallback,
}

impl CapturePipelineMode {
    pub fn initial_for(enc: &GpuEncoderInfo) -> Self {
        if enc.is_hardware {
            Self::ZeroCopyPrimary
        } else {
            Self::CpuFallback
        }
    }

    pub fn is_zero_copy(self) -> bool {
        matches!(self, Self::ZeroCopyPrimary | Self::ZeroCopyAlt)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ZeroCopyPrimary | Self::ZeroCopyAlt => "Zero-Copy",
            Self::GpuCompat => "Compat",
            Self::CpuFallback => "CPU",
        }
    }

    pub fn next_fallback(self, codec: &str, needs_scale: bool) -> Option<Self> {
        match codec {
            "h264_amf" | "hevc_amf" | "av1_amf" => match self {
                Self::ZeroCopyPrimary => Some(Self::ZeroCopyAlt),
                Self::ZeroCopyAlt => Some(Self::GpuCompat),
                Self::GpuCompat => Some(Self::CpuFallback),
                Self::CpuFallback => None,
            },
            "h264_nvenc" | "hevc_nvenc" | "av1_nvenc" => match self {
                Self::ZeroCopyPrimary | Self::ZeroCopyAlt => Some(Self::GpuCompat),
                Self::GpuCompat => Some(Self::CpuFallback),
                Self::CpuFallback => None,
            },
            "h264_qsv" | "hevc_qsv" | "av1_qsv" => match self {
                Self::ZeroCopyPrimary => Some(if needs_scale {
                    Self::ZeroCopyAlt
                } else {
                    Self::GpuCompat
                }),
                Self::ZeroCopyAlt => Some(Self::GpuCompat),
                Self::GpuCompat => Some(Self::CpuFallback),
                Self::CpuFallback => None,
            },
            _ => None,
        }
    }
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
    pub game_name: String,
    pub has_separate_tracks: bool,
    pub bookmarks: Vec<audio_core::ClipBookmark>,
}

#[derive(Debug, Clone, Default)]
pub struct ClipsRuntimeState {
    pub running: bool,
    pub buffered_seconds: f32,
    pub encoder_label: String,
    pub encoder_codec: String,
    pub is_hardware_gpu: bool,
    pub pipeline_label: String,
    pub is_zero_copy: bool,
    pub gpu_adapter_name: String,
    pub last_error: String,
    pub last_saved_path: String,
    /// The game followed now, and its program
    pub active_game: String,
    pub active_game_exe: String,
    /// On, but nothing is captured until a game opens
    pub waiting_for_game: bool,
    /// The game that just closed, while its last clip can still be saved
    pub closed_game: String,
    pub closed_seconds_left: Option<u32>,
    /// Whether pressing the shortcut now gives a clip
    pub can_save: bool,
    /// The clip shortcuts another program already owns
    pub taken_hotkeys: Vec<String>,
    pub codec_label: String,
    pub bookmark_count: usize,
    pub separate_tracks_active: bool,
    pub probe_gen: u64,
}

/// Dynamic GPU encoder cache keyed by normalized preference (`"auto"`, `"nvenc"`, `"amf"`, `"qsv"`, `"cpu"`).
/// Only populated once FFmpeg is installed so runtime tool install immediately unlocks hardware detection.
static CACHED_GPU_ENCODERS: Mutex<Option<HashMap<String, GpuEncoderInfo>>> = Mutex::new(None);
static ACTIVE_ENCODER_PREF: Mutex<Option<String>> = Mutex::new(None);
static ACTIVE_PIPELINE_SUMMARY: Mutex<Option<String>> = Mutex::new(None);
static DETECTED_GPU_ADAPTER: OnceLock<String> = OnceLock::new();

pub(crate) fn invalidate_gpu_encoder_cache() {
    *CACHED_GPU_ENCODERS.lock() = None;
}

pub(crate) fn current_clips_pipeline_summary() -> Option<String> {
    ACTIVE_PIPELINE_SUMMARY.lock().clone()
}

fn normalize_encoder_preference(pref: &str) -> &'static str {
    match pref.trim().to_ascii_lowercase().as_str() {
        "nvenc" => "nvenc",
        "amf" => "amf",
        "qsv" => "qsv",
        "cpu" => "cpu",
        _ => "auto",
    }
}

fn normalize_video_codec(video_codec: &str) -> &'static str {
    match video_codec.trim().to_ascii_lowercase().as_str() {
        "hevc" | "h265" | "h.265" => "hevc",
        "av1" => "av1",
        _ => "h264",
    }
}

pub(crate) fn video_codec_label(codec: &str) -> &'static str {
    if codec.starts_with("av1_") {
        "AV1"
    } else if codec.starts_with("hevc_") {
        "HEVC"
    } else if codec.is_empty() {
        ""
    } else {
        "H.264"
    }
}

pub(crate) fn is_separate_tracks_mode(cfg: &ClipsConfig) -> bool {
    cfg.separate_audio_tracks && cfg.capture_desktop_audio && cfg.capture_mic_audio
}

fn set_active_encoder_preference(pref: &str) {
    *ACTIVE_ENCODER_PREF.lock() = Some(normalize_encoder_preference(pref).to_string());
}

fn active_encoder_preference() -> String {
    ACTIVE_ENCODER_PREF
        .lock()
        .clone()
        .unwrap_or_else(|| "auto".to_string())
}

/// Enumerates Windows DXGI hardware adapters via `CreateDXGIFactory1` (zero subprocesses, <1 ms)
/// and returns the primary hardware GPU description (skipping software Basic Render Driver).
pub fn detected_gpu_adapter_name() -> String {
    DETECTED_GPU_ADAPTER
        .get_or_init(|| {
            #[cfg(windows)]
            {
                use windows::Win32::Graphics::Dxgi::{
                    CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
                };
                unsafe {
                    if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
                        let mut idx = 0u32;
                        while let Ok(adapter) = factory.EnumAdapters1(idx) {
                            idx += 1;
                            if let Ok(desc) = adapter.GetDesc1() {
                                if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
                                    continue;
                                }
                                let nul = desc
                                    .Description
                                    .iter()
                                    .position(|&c| c == 0)
                                    .unwrap_or(desc.Description.len());
                                let name = String::from_utf16_lossy(&desc.Description[..nul])
                                    .trim()
                                    .to_string();
                                if !name.is_empty()
                                    && !name.to_ascii_lowercase().contains("microsoft basic render")
                                {
                                    return name;
                                }
                            }
                        }
                    }
                }
            }
            String::new()
        })
        .clone()
}

/// Computes exact aspect-preserving even `(out_w, out_h)` for downscaling from `(mon_w, mon_h)` to
/// `max_height`. Returns `None` when native resolution is requested (`max_height == 0`) or when
/// the monitor is already `<= max_height`.
pub(crate) fn compute_scaled_dimensions(
    mon_w: u32,
    mon_h: u32,
    max_height: u32,
) -> Option<(u32, u32)> {
    if max_height == 0 || mon_w < 2 || mon_h < 2 || max_height >= mon_h {
        return None;
    }
    let out_h = (max_height & !1).max(2);
    let scaled_w = ((mon_w as u64 * out_h as u64) + (mon_h as u64 / 2)) / (mon_h as u64);
    let out_w = ((scaled_w as u32) & !1).max(2);
    Some((out_w, out_h))
}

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

/// Where the replay is kept in disk mode (`%LOCALAPPDATA%\JIMPEE\clips_buffer`).
fn clips_buffer_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("JIMPEE").join("clips_buffer")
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

fn cpu_fallback_encoder() -> GpuEncoderInfo {
    GpuEncoderInfo {
        codec: "libx264".into(),
        label: "CPU x264 (Fallback)".into(),
        is_hardware: false,
    }
}

fn encoder_probe_args(codec: &str) -> &'static [&'static str] {
    match codec {
        "h264_amf" => &[
            "-c:v",
            "h264_amf",
            "-usage",
            "transcoding",
            "-rc",
            "vbr_peak",
            "-bf",
            "0",
        ],
        "hevc_amf" => &[
            "-c:v",
            "hevc_amf",
            "-usage",
            "transcoding",
            "-profile",
            "main",
            "-rc",
            "vbr_peak",
            "-header_insertion_mode",
            "gop",
            "-gops_per_idr",
            "1",
            "-forced_idr",
            "true",
            "-async_depth",
            "4",
            "-skip_frame",
            "false",
        ],
        "av1_amf" => &[
            "-c:v",
            "av1_amf",
            "-usage",
            "transcoding",
            "-profile",
            "main",
            "-rc",
            "vbr_peak",
            "-header_insertion_mode",
            "gop",
            "-forced_idr",
            "true",
            "-bf",
            "0",
            "-async_depth",
            "4",
            "-skip_frame",
            "false",
        ],
        "h264_nvenc" => &["-c:v", "h264_nvenc", "-preset", "p4", "-rc", "vbr"],
        "hevc_nvenc" => &[
            "-c:v",
            "hevc_nvenc",
            "-preset",
            "p4",
            "-tune",
            "ll",
            "-profile",
            "main",
            "-rc",
            "vbr",
            "-forced-idr",
            "1",
        ],
        "av1_nvenc" => &[
            "-c:v",
            "av1_nvenc",
            "-preset",
            "p4",
            "-tune",
            "ll",
            "-rc",
            "vbr",
            "-forced-idr",
            "1",
        ],
        "h264_qsv" => &["-c:v", "h264_qsv", "-preset", "veryfast"],
        "hevc_qsv" => &[
            "-c:v",
            "hevc_qsv",
            "-preset",
            "veryfast",
            "-profile",
            "main",
            "-forced_idr",
            "1",
            "-async_depth",
            "4",
        ],
        "av1_qsv" => &[
            "-c:v",
            "av1_qsv",
            "-preset",
            "veryfast",
            "-profile",
            "main",
            "-forced_idr",
            "1",
            "-async_depth",
            "4",
        ],
        _ => &["-c:v", "libx264", "-preset", "ultrafast"],
    }
}

fn hw_encoder_descriptor(codec_family: &str, vendor: &str) -> (&'static str, &'static str, bool) {
    match (codec_family, vendor) {
        ("av1", "nvenc") => ("av1_nvenc", "NVIDIA NVENC AV1", true),
        ("hevc", "nvenc") => ("hevc_nvenc", "NVIDIA NVENC HEVC", true),
        ("h264", "nvenc") => ("h264_nvenc", "NVIDIA NVENC GPU", true),
        ("av1", "amf") => ("av1_amf", "AMD AMF AV1", true),
        ("hevc", "amf") => ("hevc_amf", "AMD AMF HEVC", true),
        ("h264", "amf") => ("h264_amf", "AMD AMF GPU", true),
        ("av1", "qsv") => ("av1_qsv", "Intel QuickSync AV1", true),
        ("hevc", "qsv") => ("hevc_qsv", "Intel QuickSync HEVC", true),
        ("h264", "qsv") => ("h264_qsv", "Intel QuickSync GPU", true),
        _ => ("libx264", "CPU x264 (Fallback)", false),
    }
}

/// Builds the ordered hardware encoder probe candidates for `(video_codec, pref, adapter_name)`.
/// Gracefully falls back within each vendor: `av1 -> hevc -> h264` (and ultimately `libx264`).
pub(crate) fn build_encoder_candidates(
    video_codec: &str,
    pref: &str,
    adapter_name: &str,
) -> Vec<(&'static str, &'static str, bool)> {
    let norm_pref = normalize_encoder_preference(pref);
    if norm_pref == "cpu" {
        return Vec::new();
    }
    let norm_codec = normalize_video_codec(video_codec);
    let codec_chain: &[&str] = match norm_codec {
        "av1" => &["av1", "hevc", "h264"],
        "hevc" => &["hevc", "h264"],
        _ => &["h264"],
    };
    let vendors: &[&str] = match norm_pref {
        "nvenc" => &["nvenc"],
        "amf" => &["amf"],
        "qsv" => &["qsv"],
        _ => {
            let adapter_l = adapter_name.to_ascii_lowercase();
            if adapter_l.contains("amd") || adapter_l.contains("radeon") {
                &["amf", "nvenc", "qsv"]
            } else if adapter_l.contains("intel")
                && !adapter_l.contains("nvidia")
                && !adapter_l.contains("geforce")
            {
                &["qsv", "nvenc", "amf"]
            } else {
                &["nvenc", "amf", "qsv"]
            }
        }
    };

    let mut out = Vec::with_capacity(vendors.len() * codec_chain.len());
    for &vendor in vendors {
        for &family in codec_chain {
            out.push(hw_encoder_descriptor(family, vendor));
        }
    }
    out
}

/// Runs a short FFmpeg GPU encoder probe with a hard wall-clock timeout and null stdio
/// so a hanging/broken GPU driver DLL can never block the supervisor thread indefinitely.
fn run_probe_with_timeout(cmd: &mut Command, timeout: Duration) -> bool {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    assign_child_to_kill_job(&child);
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Probes available GPU hardware encoders using `"auto"` priority (adapter-aware NVENC/AMF/QSV -> x264).
/// Never permanently caches `"FFmpeg not installed"` so installing FFmpeg at runtime works immediately.
pub fn detect_gpu_encoder() -> GpuEncoderInfo {
    detect_gpu_encoder_for_preference("auto")
}

/// Probes available GPU hardware encoders honoring a user preference
/// (`"auto"`, `"nvenc"`, `"amf"`, `"qsv"`, or `"cpu"`).
pub fn detect_gpu_encoder_for_preference(pref: &str) -> GpuEncoderInfo {
    detect_gpu_encoder_for_codec_and_pref("h264", pref)
}

/// Probes available GPU hardware encoders honoring both requested `video_codec`
/// (`"h264"`, `"hevc"`, `"av1"`) and `encoder_preference` (`"auto"`, `"nvenc"`, `"amf"`, `"qsv"`, `"cpu"`),
/// with automatic graceful codec fallback (`av1 -> hevc -> h264 -> libx264`).
pub fn detect_gpu_encoder_for_codec_and_pref(video_codec: &str, pref: &str) -> GpuEncoderInfo {
    let norm_codec = normalize_video_codec(video_codec);
    let norm_pref = normalize_encoder_preference(pref);
    let cache_key = format!("{norm_codec}:{norm_pref}");
    if let Some(cached) = CACHED_GPU_ENCODERS
        .lock()
        .as_ref()
        .and_then(|m| m.get(&cache_key))
        .cloned()
    {
        return cached;
    }

    let tools = check_studio_tools();
    let Some(ffmpeg) = tools.ffmpeg_path else {
        return GpuEncoderInfo {
            codec: "libx264".into(),
            label: "FFmpeg not installed".into(),
            is_hardware: false,
        };
    };

    if norm_pref == "cpu" {
        let cpu = GpuEncoderInfo {
            codec: "libx264".into(),
            label: "CPU x264".into(),
            is_hardware: false,
        };
        CACHED_GPU_ENCODERS
            .lock()
            .get_or_insert_with(HashMap::new)
            .insert(cache_key, cpu.clone());
        return cpu;
    }

    let adapter = detected_gpu_adapter_name();
    let candidates = build_encoder_candidates(norm_codec, norm_pref, &adapter);

    let mut detected = cpu_fallback_encoder();
    for (codec, label, hw) in candidates {
        let mut cmd = Command::new(&ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=320x192:d=0.1",
            "-pix_fmt",
            "nv12",
            "-frames:v",
            "2",
        ]);
        cmd.args(encoder_probe_args(codec));
        cmd.args(["-f", "null", "-"]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if run_probe_with_timeout(&mut cmd, Duration::from_secs(4)) {
            detected = GpuEncoderInfo {
                codec: codec.into(),
                label: label.into(),
                is_hardware: hw,
            };
            break;
        }
    }

    CACHED_GPU_ENCODERS
        .lock()
        .get_or_insert_with(HashMap::new)
        .insert(cache_key, detected.clone());
    detected
}

fn quality_params(quality: &str) -> (u32, u32, u32) {
    match quality {
        "High" => (19, 16, 22),
        "Compact" => (27, 6, 9),
        _ => (23, 10, 14), // Balanced
    }
}

/// What keeping the replay costs with these settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReplayEstimate {
    /// Memory needed for the chosen length, at most
    pub memory_mb: u32,
    /// Written per hour in disk mode, on average
    pub disk_gb_per_hour: f32,
}

fn replay_audio_mbps(cfg: &ClipsConfig) -> f32 {
    if is_separate_tracks_mode(cfg) {
        0.480 // 192k + 160k + 128k
    } else {
        0.192
    }
}

pub fn replay_estimate(cfg: &ClipsConfig) -> ReplayEstimate {
    let (_, mbps, max_mbps) = quality_params(&cfg.quality);
    let audio = replay_audio_mbps(cfg);
    let megabytes = (max_mbps as f32 + audio) * cfg.buffer_seconds as f32 / 8.0;
    ReplayEstimate {
        memory_mb: megabytes.round() as u32,
        disk_gb_per_hour: (mbps as f32 + audio) * 3600.0 / 8.0 / 1000.0,
    }
}

/// Hard limit of the replay buffer: the chosen length, plus the 2 s a clip may begin early and the
/// 2 s of peaks encoders are allowed.
fn replay_max_bytes(cfg: &ClipsConfig) -> u64 {
    let (_, _, max_mbps) = quality_params(&cfg.quality);
    let bytes_per_sec = (f64::from(max_mbps) + f64::from(replay_audio_mbps(cfg))) * 1e6 / 8.0;
    (bytes_per_sec * f64::from(cfg.buffer_seconds + 4)) as u64
}

pub(crate) fn build_video_encoder_args(
    enc: &GpuEncoderInfo,
    fps: u32,
    quality: &str,
    include_sw_pix_fmt: bool,
) -> Vec<String> {
    let (cq, mbps, max_mbps) = quality_params(quality);
    let cq_av1 = ((cq * 63 + 25) / 51).min(63);
    let gop = (fps * 2).to_string(); // a key image every 2 seconds, where a clip can begin
    let bufsize = format!("{}M", max_mbps * 2);
    let amf_quality = if quality == "Compact" {
        "speed"
    } else {
        "balanced"
    };
    match enc.codec.as_str() {
        "h264_nvenc" => {
            let mut args = vec![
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
                "-bufsize".into(),
                bufsize,
                "-g".into(),
                gop,
                "-forced-idr".into(),
                "1".into(),
            ];
            if include_sw_pix_fmt {
                args.push("-pix_fmt".into());
                args.push("nv12".into());
            }
            args
        }
        "hevc_nvenc" => {
            let mut args = vec![
                "-c:v".into(),
                "hevc_nvenc".into(),
                "-preset".into(),
                "p4".into(),
                "-tune".into(),
                "ll".into(),
                "-profile".into(),
                "main".into(),
                "-rc".into(),
                "vbr".into(),
                "-cq".into(),
                cq.to_string(),
                "-b:v".into(),
                format!("{mbps}M"),
                "-maxrate".into(),
                format!("{max_mbps}M"),
                "-bufsize".into(),
                bufsize,
                "-g".into(),
                gop,
                "-forced-idr".into(),
                "1".into(),
            ];
            if include_sw_pix_fmt {
                args.push("-pix_fmt".into());
                args.push("nv12".into());
            }
            args
        }
        "av1_nvenc" => {
            let mut args = vec![
                "-c:v".into(),
                "av1_nvenc".into(),
                "-preset".into(),
                "p4".into(),
                "-tune".into(),
                "ll".into(),
                "-rc".into(),
                "vbr".into(),
                "-cq".into(),
                cq_av1.to_string(),
                "-b:v".into(),
                format!("{mbps}M"),
                "-maxrate".into(),
                format!("{max_mbps}M"),
                "-bufsize".into(),
                bufsize,
                "-g".into(),
                gop,
                "-forced-idr".into(),
                "1".into(),
            ];
            if include_sw_pix_fmt {
                args.push("-pix_fmt".into());
                args.push("nv12".into());
            }
            args
        }
        "h264_amf" => {
            let mut args = vec![
                "-c:v".into(),
                "h264_amf".into(),
                "-usage".into(),
                "transcoding".into(),
                "-quality".into(),
                amf_quality.into(),
                "-profile".into(),
                "high".into(),
                "-rc".into(),
                "vbr_peak".into(),
                "-b:v".into(),
                format!("{mbps}M"),
                "-maxrate".into(),
                format!("{max_mbps}M"),
                "-bufsize".into(),
                bufsize,
                "-g".into(),
                gop.clone(),
                "-header_spacing".into(),
                gop,
                "-forced_idr".into(),
                "true".into(),
                "-bf".into(),
                "0".into(),
                "-async_depth".into(),
                "4".into(),
                "-frame_skipping".into(),
                "false".into(),
            ];
            if include_sw_pix_fmt {
                args.push("-pix_fmt".into());
                args.push("nv12".into());
            }
            args
        }
        "hevc_amf" => {
            let mut args = vec![
                "-c:v".into(),
                "hevc_amf".into(),
                "-usage".into(),
                "transcoding".into(),
                "-quality".into(),
                amf_quality.into(),
                "-profile".into(),
                "main".into(),
                "-rc".into(),
                "vbr_peak".into(),
                "-b:v".into(),
                format!("{mbps}M"),
                "-maxrate".into(),
                format!("{max_mbps}M"),
                "-bufsize".into(),
                bufsize,
                "-g".into(),
                gop,
                "-header_insertion_mode".into(),
                "gop".into(),
                "-gops_per_idr".into(),
                "1".into(),
                "-forced_idr".into(),
                "true".into(),
                "-async_depth".into(),
                "4".into(),
                "-skip_frame".into(),
                "false".into(),
            ];
            if include_sw_pix_fmt {
                args.push("-pix_fmt".into());
                args.push("nv12".into());
            }
            args
        }
        "av1_amf" => {
            let mut args = vec![
                "-c:v".into(),
                "av1_amf".into(),
                "-usage".into(),
                "transcoding".into(),
                "-quality".into(),
                amf_quality.into(),
                "-profile".into(),
                "main".into(),
                "-rc".into(),
                "vbr_peak".into(),
                "-b:v".into(),
                format!("{mbps}M"),
                "-maxrate".into(),
                format!("{max_mbps}M"),
                "-bufsize".into(),
                bufsize,
                "-g".into(),
                gop,
                "-header_insertion_mode".into(),
                "gop".into(),
                "-forced_idr".into(),
                "true".into(),
                "-bf".into(),
                "0".into(),
                "-async_depth".into(),
                "4".into(),
                "-skip_frame".into(),
                "false".into(),
            ];
            if include_sw_pix_fmt {
                args.push("-pix_fmt".into());
                args.push("nv12".into());
            }
            args
        }
        "h264_qsv" => {
            let mut args = vec![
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
                "-bufsize".into(),
                bufsize,
                "-g".into(),
                gop,
                "-forced_idr".into(),
                "true".into(),
            ];
            if include_sw_pix_fmt {
                args.push("-pix_fmt".into());
                args.push("nv12".into());
            }
            args
        }
        "hevc_qsv" => {
            let mut args = vec![
                "-c:v".into(),
                "hevc_qsv".into(),
                "-preset".into(),
                "veryfast".into(),
                "-profile".into(),
                "main".into(),
                "-global_quality".into(),
                cq.to_string(),
                "-b:v".into(),
                format!("{mbps}M"),
                "-maxrate".into(),
                format!("{max_mbps}M"),
                "-bufsize".into(),
                bufsize,
                "-g".into(),
                gop,
                "-forced_idr".into(),
                "1".into(),
                "-async_depth".into(),
                "4".into(),
            ];
            if include_sw_pix_fmt {
                args.push("-pix_fmt".into());
                args.push("nv12".into());
            }
            args
        }
        "av1_qsv" => {
            let mut args = vec![
                "-c:v".into(),
                "av1_qsv".into(),
                "-preset".into(),
                "veryfast".into(),
                "-profile".into(),
                "main".into(),
                "-global_quality".into(),
                cq.to_string(),
                "-b:v".into(),
                format!("{mbps}M"),
                "-maxrate".into(),
                format!("{max_mbps}M"),
                "-bufsize".into(),
                bufsize,
                "-g".into(),
                gop,
                "-forced_idr".into(),
                "1".into(),
                "-async_depth".into(),
                "4".into(),
            ];
            if include_sw_pix_fmt {
                args.push("-pix_fmt".into());
                args.push("nv12".into());
            }
            args
        }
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
            bufsize,
            "-g".into(),
            gop,
            "-sc_threshold".into(),
            "0".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
        ],
    }
}

/// `(thread_args, lavfi_input_spec, optional_vf_filter)`
pub(crate) type ReplayCaptureArgs = (Vec<String>, String, Option<String>);

/// Builds the screen capture arguments for the active replay capture tier.
pub(crate) fn build_replay_capture_args(
    enc: &GpuEncoderInfo,
    mode: CapturePipelineMode,
    fps: u32,
    max_height: u32,
    screen: &Screen,
) -> ReplayCaptureArgs {
    let scaled = compute_scaled_dimensions(screen.width, screen.height, max_height);
    let gfxcapture = |size: Option<(u32, u32)>| {
        let which = match screen.monitor {
            0 => "monitor_idx=0".to_string(),
            // Windows only uses the low 32 bits of these
            monitor => format!("hmonitor={}", monitor as u32),
        };
        let size = size.map_or(String::new(), |(w, h)| format!(":width={w}:height={h}"));
        format!(
            "gfxcapture={which}:max_framerate={fps}{size}:resize_mode=scale_aspect:scale_mode=bilinear:capture_cursor=1:display_border=0"
        )
    };
    let native = match screen.output {
        Some(n) => format!(
            "ddagrab=output_idx={n}:framerate={fps}:draw_mouse=1:output_fmt=8bit:allow_fallback=1"
        ),
        None => gfxcapture(None),
    };
    let resized = if scaled.is_some() {
        gfxcapture(scaled)
    } else {
        native.clone()
    };
    let sw_vf = || match max_height {
        720 => "hwdownload,format=bgra,scale=-2:'min(720,ih)':flags=fast_bilinear".to_string(),
        1080 => "hwdownload,format=bgra,scale=-2:'min(1080,ih)':flags=fast_bilinear".to_string(),
        _ => "hwdownload,format=bgra".to_string(),
    };

    let threads: Vec<String> = match mode {
        CapturePipelineMode::ZeroCopyPrimary | CapturePipelineMode::ZeroCopyAlt => vec![
            "-threads".into(),
            "2".into(),
            "-filter_threads".into(),
            "1".into(),
        ],
        CapturePipelineMode::GpuCompat => vec![
            "-threads".into(),
            "2".into(),
            "-filter_threads".into(),
            "2".into(),
        ],
        CapturePipelineMode::CpuFallback => vec![
            "-threads".into(),
            "4".into(),
            "-filter_threads".into(),
            "2".into(),
        ],
    };

    match (enc.codec.as_str(), mode) {
        ("h264_amf" | "hevc_amf" | "av1_amf", CapturePipelineMode::ZeroCopyPrimary) => {
            let vf = if let Some((w, h)) = scaled {
                format!("hwmap=derive_device=amf,vpp_amf=w={w}:h={h}:format=nv12:scale_type=bilinear:color_profile=bt709")
            } else {
                "hwmap=derive_device=amf,vpp_amf=format=nv12:color_profile=bt709".to_string()
            };
            (threads, native, Some(vf))
        }
        ("h264_amf" | "hevc_amf" | "av1_amf", CapturePipelineMode::ZeroCopyAlt) => {
            (threads, resized, None)
        }
        (
            "h264_nvenc" | "hevc_nvenc" | "av1_nvenc",
            CapturePipelineMode::ZeroCopyPrimary | CapturePipelineMode::ZeroCopyAlt,
        ) => (threads, resized, None),
        ("h264_qsv" | "hevc_qsv" | "av1_qsv", CapturePipelineMode::ZeroCopyPrimary) => {
            let vf = if let Some((w, h)) = scaled {
                format!("hwmap=derive_device=qsv,scale_qsv=w={w}:h={h}:format=nv12")
            } else {
                "hwmap=derive_device=qsv,scale_qsv=format=nv12".to_string()
            };
            (threads, native, Some(vf))
        }
        ("h264_qsv" | "hevc_qsv" | "av1_qsv", CapturePipelineMode::ZeroCopyAlt) => (
            threads,
            resized,
            Some("hwmap=derive_device=qsv,scale_qsv=format=nv12".to_string()),
        ),
        _ => (threads, native, Some(sw_vf())),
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
        use windows::core::PCWSTR;
        use windows::Win32::Media::Audio::{
            eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
            MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
        };
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let flow = if is_loopback { eRender } else { eCapture };
            let device = if let Some(id) = device_id {
                let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
                enumerator
                    .GetDevice(PCWSTR(wide.as_ptr()))
                    .or_else(|_| enumerator.GetDefaultAudioEndpoint(flow, eConsole))
                    .ok()?
            } else {
                enumerator.GetDefaultAudioEndpoint(flow, eConsole).ok()?
            };

            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).ok()?;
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
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &fmt, None)
                .ok()?;
            let capture: IAudioCaptureClient = client.GetService().ok()?;
            client.Start().ok()?;
            Some(Self { client, capture })
        }
    }

    /// Drains available WASAPI packets into `queue`.
    /// Returns `false` if the WASAPI endpoint was invalidated/disconnected so the supervisor reopens it.
    fn drain_into(&self, queue: &mut VecDeque<f32>, max_samples: usize) -> bool {
        use windows::Win32::Media::Audio::AUDCLNT_BUFFERFLAGS_SILENT;
        unsafe {
            loop {
                let pkt = match self.capture.GetNextPacketSize() {
                    Ok(n) if n > 0 => n,
                    Ok(_) => break,
                    Err(_) => return false,
                };
                let mut data_ptr = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                if self
                    .capture
                    .GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None)
                    .is_err()
                {
                    return false;
                }
                let n_samples = frames as usize * AUDIO_CH;
                if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                    queue.resize(queue.len() + n_samples, 0.0);
                } else {
                    let slice = std::slice::from_raw_parts(data_ptr as *const f32, n_samples);
                    queue.extend(slice.iter().map(|&s| if s.is_finite() { s } else { 0.0 }));
                }
                if self.capture.ReleaseBuffer(frames).is_err() {
                    return false;
                }
                if pkt == 0 {
                    break;
                }
            }
            // Prevent latency buildup if Windows bursts packets (keep stereo frame alignment!)
            if queue.len() > max_samples {
                let drop_n = (queue.len() - max_samples) & !1;
                queue.drain(..drop_n);
            }
        }
        true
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
                    let Ok(buf_frames) = client.GetBufferSize() else {
                        return;
                    };
                    let Ok(render) = client.GetService::<IAudioRenderClient>() else {
                        return;
                    };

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
// GPU Instant Replay Manager
// ============================================================================

const AUDIO_3TRACK_FILTER_COMPLEX: &str = "[1:a]asplit=3[a_in0][a_in1][a_in2];[a_in0]pan=stereo|c0=0.85*c0+0.85*c2|c1=0.85*c1+0.85*c3[a_mix];[a_in1]pan=stereo|c0=c0|c1=c1[a_game];[a_in2]pan=stereo|c0=c2|c1=c3[a_mic]";
const GAME_POLL_INTERVAL: Duration = Duration::from_millis(1500);
/// How long the last clip can still be saved once capture has stopped.
const SAVE_AFTER_CLOSE: Duration = Duration::from_secs(60);

fn prune_expired_bookmarks(
    bookmarks: &mut Vec<(Instant, String)>,
    buffer_seconds: u32,
    now: Instant,
) {
    let max_age = bookmark_max_age(buffer_seconds);
    bookmarks.retain(|(ts, _)| now.saturating_duration_since(*ts) <= max_age);
}

fn bookmark_max_age(buffer_seconds: u32) -> Duration {
    Duration::from_secs(u64::from(buffer_seconds.max(5)) + 5)
}

fn new_replay_buffer(cfg: &ClipsConfig, dir: &Path) -> ReplayBuffer {
    ReplayBuffer::new(
        cfg.replay_storage,
        dir.to_path_buf(),
        cfg.buffer_seconds,
        replay_max_bytes(cfg),
    )
}

pub(crate) fn resolve_saved_bookmarks(
    raw: &[(Instant, String)],
    save_time: Instant,
    clip_duration_sec: f32,
) -> Vec<audio_core::ClipBookmark> {
    if !clip_duration_sec.is_finite() || clip_duration_sec <= 0.0 {
        return Vec::new();
    }
    let mut out: Vec<audio_core::ClipBookmark> = raw
        .iter()
        .filter_map(|(ts, label)| {
            if *ts > save_time {
                return None;
            }
            let age = save_time.saturating_duration_since(*ts).as_secs_f32();
            if age > clip_duration_sec + 1.5 {
                return None;
            }
            let time_sec = (clip_duration_sec - age).clamp(0.0, clip_duration_sec);
            Some(audio_core::ClipBookmark {
                time_sec,
                label: label.clone(),
            })
        })
        .collect();
    out.sort_by(|a, b| a.time_sec.total_cmp(&b.time_sec));
    out
}

fn sanitize_clip_prefix(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(48));
    let mut prev_sep = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_sep = false;
        } else if (ch == '_' || ch == '-' || ch == ' ') && !prev_sep && !out.is_empty() {
            out.push('_');
            prev_sep = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    out.trim_matches('_').to_string()
}

struct RecorderShared {
    config: ClipsConfig,
    desktop_device_id: Option<String>,
    mic_device_id: Option<String>,
    running: bool,
    waiting_for_game: bool,
    active_game: Option<ActiveGameInfo>,
    /// What the buffer holds: its game, its audio layout, and since when nothing is added to it
    clip_game: Option<ActiveGameInfo>,
    clip_separate_tracks: bool,
    capture_ended: Option<Instant>,
    encoder: GpuEncoderInfo,
    pipeline_mode: CapturePipelineMode,
    gpu_adapter_name: String,
    last_error: String,
    last_saved_path: String,
    bookmarks: Vec<(Instant, String)>,
    probe_gen: u64,
    /// Open while the buffer holds something
    hotkeys: Arc<ClipHotkeyGate>,
}

impl RecorderShared {
    /// Time left to save what the buffer holds: `None` when it is too late, no limit while running.
    fn time_left_to_save(&self, now: Instant, save_after_close: Duration) -> Option<Duration> {
        if self.running {
            return Some(Duration::MAX);
        }
        save_after_close
            .checked_sub(now.saturating_duration_since(self.capture_ended?))
            .filter(|left| !left.is_zero())
    }

    /// The moment a clip saved now would end.
    fn clip_end(&self, now: Instant) -> Instant {
        if self.running {
            now
        } else {
            self.capture_ended.unwrap_or(now)
        }
    }

    fn why_nothing_to_save(&self) -> String {
        if !self.config.enabled {
            "Instant Replay is off. Turn it on first.".into()
        } else if self.waiting_for_game {
            "Waiting for a game: there is nothing to save yet.".into()
        } else if !self.last_error.is_empty() {
            self.last_error.clone()
        } else {
            "Instant Replay is just starting. Try again in a moment.".into()
        }
    }
}

type ShowPopup = Box<dyn Fn(&str, &str) + Send>;

/// What the recorder is built on.
pub(crate) struct RecorderParts {
    pub probe: Box<dyn GameProbe>,
    /// Recorded instead of a screen (gives an FFmpeg `lavfi` input for each)
    pub video_source: Option<Box<dyn Fn(MonitorId) -> String + Send>>,
    /// Shows a title and a line of text over the game
    pub show_popup: ShowPopup,
    /// Used instead of the installed one
    pub ffmpeg: Option<PathBuf>,
    pub buffer_dir: PathBuf,
    /// How often to look for games
    pub poll: Duration,
    pub save_after_close: Duration,
}

impl Default for RecorderParts {
    fn default() -> Self {
        Self {
            probe: Box::new(SystemGameProbe::default()),
            video_source: None,
            show_popup: Box::new(crate::clips_overlay::show_clip_toast),
            ffmpeg: None,
            buffer_dir: clips_buffer_dir(),
            poll: GAME_POLL_INTERVAL,
            save_after_close: SAVE_AFTER_CLOSE,
        }
    }
}

pub struct ClipRecorder {
    shared: Arc<Mutex<RecorderShared>>,
    /// Locked after `shared` whenever both are needed
    buffer: Arc<Mutex<ReplayBuffer>>,
    ffmpeg: Option<PathBuf>,
    save_after_close: Duration,
    wake_cv: Arc<Condvar>,
    want_active: Arc<AtomicBool>,
    restart_req: Arc<AtomicBool>,
    redetect_req: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    active_ffmpeg_pid: Arc<AtomicU32>,
    handle: Option<JoinHandle<()>>,
}

impl ClipRecorder {
    pub fn new(
        initial_cfg: &ClipsConfig,
        desktop_device_id: Option<String>,
        mic_device_id: Option<String>,
    ) -> Self {
        Self::with_parts(
            initial_cfg,
            desktop_device_id,
            mic_device_id,
            RecorderParts::default(),
        )
    }

    pub(crate) fn with_parts(
        initial_cfg: &ClipsConfig,
        desktop_device_id: Option<String>,
        mic_device_id: Option<String>,
        parts: RecorderParts,
    ) -> Self {
        set_active_encoder_preference(&initial_cfg.encoder_preference);
        let initial_enc = GpuEncoderInfo {
            codec: String::new(),
            label: "Detecting GPU...".into(),
            is_hardware: false,
        };
        let want_active = Arc::new(AtomicBool::new(initial_cfg.enabled));
        let restart_req = Arc::new(AtomicBool::new(false));
        let redetect_req = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let active_ffmpeg_pid = Arc::new(AtomicU32::new(0));
        let wake_cv = Arc::new(Condvar::new());
        let shared = Arc::new(Mutex::new(RecorderShared {
            config: initial_cfg.clone(),
            desktop_device_id,
            mic_device_id,
            running: false,
            waiting_for_game: false,
            active_game: None,
            clip_game: None,
            clip_separate_tracks: false,
            capture_ended: None,
            encoder: initial_enc,
            pipeline_mode: CapturePipelineMode::ZeroCopyPrimary,
            gpu_adapter_name: String::new(),
            last_error: String::new(),
            last_saved_path: String::new(),
            bookmarks: Vec::new(),
            probe_gen: 0,
            hotkeys: Arc::default(),
        }));
        let buffer = Arc::new(Mutex::new(new_replay_buffer(
            initial_cfg,
            &parts.buffer_dir,
        )));
        let ffmpeg = parts.ffmpeg.clone();
        let save_after_close = parts.save_after_close;

        let sh = shared.clone();
        let buf = buffer.clone();
        let cv = wake_cv.clone();
        let wa = want_active.clone();
        let rr = restart_req.clone();
        let rd = redetect_req.clone();
        let sf = stop_flag.clone();
        let pid_arc = active_ffmpeg_pid.clone();

        let handle = thread::Builder::new()
            .name("jimpee-clip-replay".into())
            .spawn(move || run_replay_supervisor(sh, buf, cv, wa, rr, rd, sf, pid_arc, parts))
            .ok();

        Self {
            shared,
            buffer,
            ffmpeg,
            save_after_close,
            wake_cv,
            want_active,
            restart_req,
            redetect_req,
            stop_flag,
            active_ffmpeg_pid,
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
        set_active_encoder_preference(&cfg.encoder_preference);
        {
            let mut sh = self.shared.lock();
            let pref_changed = sh.config.encoder_preference != cfg.encoder_preference;
            let codec_changed = sh.config.video_codec != cfg.video_codec;
            let tracks_mode_changed =
                is_separate_tracks_mode(&sh.config) != is_separate_tracks_mode(cfg);
            sh.config = cfg.clone();
            sh.desktop_device_id = desktop_device_id;
            sh.mic_device_id = mic_device_id;
            if pref_changed || codec_changed {
                sh.encoder = GpuEncoderInfo {
                    codec: String::new(),
                    label: "Detecting GPU...".into(),
                    is_hardware: false,
                };
                sh.pipeline_mode = CapturePipelineMode::ZeroCopyPrimary;
                sh.last_error.clear();
            }
            // Store wake predicates while holding `shared` so `wake_cv.wait` can never miss a wakeup.
            self.want_active.store(cfg.enabled, Ordering::Release);
            if pref_changed || codec_changed {
                self.redetect_req.store(true, Ordering::Release);
            }
            if restart_if_running || pref_changed || codec_changed || tracks_mode_changed {
                self.restart_req.store(true, Ordering::Release);
            }
        }
        self.wake_cv.notify_all();
    }

    /// Invalidates cached GPU probe results, resets any fallback tier, and re-probes immediately
    /// on the background supervisor thread (restarting Instant Replay if currently active).
    pub fn redetect_gpu(&self) {
        invalidate_gpu_encoder_cache();
        {
            let mut sh = self.shared.lock();
            sh.encoder = GpuEncoderInfo {
                codec: String::new(),
                label: "Detecting GPU...".into(),
                is_hardware: false,
            };
            sh.pipeline_mode = CapturePipelineMode::ZeroCopyPrimary;
            sh.last_error.clear();
            // Store wake predicates while holding `shared` to prevent Condvar lost wakeups.
            self.redetect_req.store(true, Ordering::Release);
            self.restart_req.store(true, Ordering::Release);
        }
        self.wake_cv.notify_all();
    }

    /// Open while a clip can be saved, whether or not JIMPEE's window is.
    pub fn hotkey_gate(&self) -> Arc<ClipHotkeyGate> {
        self.shared.lock().hotkeys.clone()
    }

    pub fn runtime_state(&self) -> ClipsRuntimeState {
        let sh = self.shared.lock();
        let now = Instant::now();
        let time_left = sh.time_left_to_save(now, self.save_after_close);
        let buffered_seconds = match time_left {
            Some(_) => self.buffer.lock().buffered_seconds(),
            None => 0.0,
        }
        .min(sh.config.buffer_seconds as f32);
        let can_save = buffered_seconds > 0.0;
        let just_closed = can_save && sh.waiting_for_game;
        let is_zero_copy = sh.encoder.is_hardware && sh.pipeline_mode.is_zero_copy();
        let pipeline_label = if sh.encoder.codec.is_empty() {
            String::new()
        } else if sh.encoder.is_hardware {
            sh.pipeline_mode.label().to_string()
        } else {
            "CPU".to_string()
        };
        let (active_game, active_game_exe) = sh
            .active_game
            .as_ref()
            .map(|g| (g.display_name.clone(), g.exe_name.clone()))
            .unwrap_or_default();
        let closed_game = sh
            .clip_game
            .as_ref()
            .filter(|_| just_closed)
            .map(|g| g.display_name.clone())
            .unwrap_or_default();
        let codec_label = video_codec_label(&sh.encoder.codec).to_string();
        let bookmark_count = if can_save {
            let clip_end = sh.clip_end(now);
            let max_age = bookmark_max_age(sh.config.buffer_seconds);
            sh.bookmarks
                .iter()
                .filter(|(ts, _)| clip_end.saturating_duration_since(*ts) <= max_age)
                .count()
        } else {
            0
        };
        ClipsRuntimeState {
            running: sh.running,
            buffered_seconds,
            encoder_label: sh.encoder.label.clone(),
            encoder_codec: sh.encoder.codec.clone(),
            is_hardware_gpu: sh.encoder.is_hardware,
            pipeline_label,
            is_zero_copy,
            gpu_adapter_name: sh.gpu_adapter_name.clone(),
            last_error: sh.last_error.clone(),
            last_saved_path: sh.last_saved_path.clone(),
            active_game,
            active_game_exe,
            waiting_for_game: sh.waiting_for_game,
            closed_game,
            closed_seconds_left: time_left
                .filter(|_| just_closed)
                .map(|left| left.as_secs_f32().ceil() as u32),
            can_save,
            taken_hotkeys: sh.hotkeys.taken(),
            codec_label,
            bookmark_count,
            separate_tracks_active: sh.running && sh.clip_separate_tracks,
            probe_gen: sh.probe_gen,
        }
    }

    /// Records a highlight bookmark at the current replay buffer position.
    pub fn add_bookmark(&self, label: Option<String>) -> Result<audio_core::ClipBookmark, String> {
        let (bookmark, show_overlay, count) = {
            let mut sh = self.shared.lock();
            let now = Instant::now();
            let time_sec = match sh.time_left_to_save(now, self.save_after_close) {
                Some(_) => self.buffer.lock().buffered_seconds(),
                None => 0.0,
            };
            if time_sec <= 0.0 {
                return Err(sh.why_nothing_to_save());
            }
            let now = sh.clip_end(now);
            let buf_secs = sh.config.buffer_seconds;
            prune_expired_bookmarks(&mut sh.bookmarks, buf_secs, now);
            let clean_label = label
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("Highlight #{}", sh.bookmarks.len() + 1));
            let time_sec = time_sec.min(buf_secs as f32);
            sh.bookmarks.push((now, clean_label.clone()));
            let count = sh.bookmarks.len();
            (
                audio_core::ClipBookmark {
                    time_sec,
                    label: clean_label,
                },
                sh.config.show_save_overlay,
                count,
            )
        };

        if show_overlay {
            crate::clips_overlay::show_clip_toast(
                "Bookmark ajouté",
                &format!("{} · #{count}", bookmark.label),
            );
        }
        Ok(bookmark)
    }

    /// Writes what the replay buffer holds to the clips folder, without re-encoding.
    ///
    /// When the screen changed size on the way (a game leaving exclusive fullscreen does that),
    /// each size is a clip of its own; the most recent one is returned.
    pub fn save_replay(&self) -> Result<SavedClipInfo, String> {
        let now = Instant::now();
        let (held, mut parts) = {
            let mut sh = self.shared.lock();
            if sh.time_left_to_save(now, self.save_after_close).is_none() {
                return Err(sh.why_nothing_to_save());
            }
            // From here on the clip is safe: whatever the capture does next cannot change it
            let parts = self.buffer.lock().snapshot()?;
            if parts.is_empty() {
                return Err(sh.why_nothing_to_save());
            }
            let clip_end = sh.clip_end(now);
            let buf_secs = sh.config.buffer_seconds;
            prune_expired_bookmarks(&mut sh.bookmarks, buf_secs, clip_end);
            let held = HeldReplay {
                cfg: sh.config.clone(),
                game: sh.clip_game.clone().filter(|_| sh.config.auto_detect_game),
                separate_tracks: sh.clip_separate_tracks,
                end: clip_end,
                bookmarks: sh.bookmarks.clone(),
            };
            (held, parts)
        };
        let newest = parts.pop().ok_or("Nothing to save yet.")?;
        // A moment too short to be worth a file of its own
        parts.retain(|part| part.duration_sec() >= 1.0);

        let ffmpeg = self
            .ffmpeg
            .clone()
            .or_else(|| check_studio_tools().ffmpeg_path)
            .ok_or("FFmpeg not installed. Open Studio -> Install Tools first.")?;
        for part in parts {
            write_replay_part(&ffmpeg, &held, part)?;
        }
        let info = write_replay_part(&ffmpeg, &held, newest)?;

        if held.cfg.save_sound {
            play_clip_saved_chime(self.shared.lock().desktop_device_id.clone());
        }
        if held.cfg.show_save_overlay {
            let dur_label = format!("{}s", info.duration_sec.round().max(1.0) as u32);
            let subtitle = if !info.game_name.is_empty() {
                format!("{} · {dur_label}", info.game_name)
            } else {
                format!("{} · {dur_label}", info.name)
            };
            crate::clips_overlay::show_clip_toast("Clip sauvegardé !", &subtitle);
        }

        self.shared.lock().last_saved_path = info.path.clone();
        Ok(info)
    }

    pub fn signal_stop(&self) {
        let running = {
            // Hold the Condvar mutex while setting stop/active flags so `wake_cv.wait`
            // in the supervisor thread can never miss the shutdown notification.
            let sh = self.shared.lock();
            self.want_active.store(false, Ordering::Release);
            self.stop_flag.store(true, Ordering::Release);
            sh.running
        };
        if !running {
            // Quitting right after a game closed: leave no file behind
            free_replay(&self.shared, &self.buffer);
        }
        self.wake_cv.notify_all();
    }
}

impl Drop for ClipRecorder {
    fn drop(&mut self) {
        self.signal_stop();
        if let Some(h) = self.handle.take() {
            // Give the supervisor up to 900 ms for graceful FFmpeg EOF exit; if a GPU driver
            // hung FFmpeg and stalled stdin write_all, forcibly terminate FFmpeg so Drop never hangs.
            let deadline = Instant::now() + Duration::from_millis(900);
            while !h.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            if !h.is_finished() {
                let pid = self.active_ffmpeg_pid.swap(0, Ordering::AcqRel);
                terminate_process_by_pid(pid);
            }
            let _ = h.join();
        }
    }
}

/// What goes with the video when a replay is saved.
struct HeldReplay {
    cfg: ClipsConfig,
    game: Option<ActiveGameInfo>,
    separate_tracks: bool,
    /// The moment the replay ends, which bookmarks count back from
    end: Instant,
    bookmarks: Vec<(Instant, String)>,
}

fn write_replay_part(
    ffmpeg: &Path,
    held: &HeldReplay,
    mut part: ReplaySnapshot,
) -> Result<SavedClipInfo, String> {
    let held_seconds = part.duration_sec();
    let part_end = held
        .end
        .checked_sub(Duration::from_secs_f32(part.age_sec().max(0.0)))
        .unwrap_or(held.end);

    let out_dir = clips_output_dir(&held.cfg.output_dir);
    let stem_prefix = held
        .game
        .as_ref()
        .map(|g| sanitize_clip_prefix(&g.safe_prefix))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "JIMPEE_Clip".to_string());
    let stem = format!("{stem_prefix}_{}", format_local_timestamp());
    let mut tmp_mp4 =
        TempFileGuard::new(out_dir.join(format!(".replay_{}.tmp.mp4", next_unique_id())));

    let mut cmd = Command::new(ffmpeg);
    cmd.args(build_save_replay_ffmpeg_args(
        held.separate_tracks,
        tmp_mp4.path(),
    ));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = run_cmd_output_in_job_with_input(&mut cmd, move |input| part.write_to(input))
        .map_err(|e| format!("Failed to save replay clip: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            "Failed to save replay clip.".into()
        } else {
            stderr
        });
    }

    let out_mp4 = {
        // One at a time, so two quick saves never pick the same name
        static NAMING: Mutex<()> = Mutex::new(());
        let _one_at_a_time = NAMING.lock();
        let out_mp4 = unique_clip_path(&out_dir, &stem);
        fs::rename(tmp_mp4.path(), &out_mp4)
            .map_err(|e| format!("Failed to finalize saved clip: {e}"))?;
        out_mp4
    };
    tmp_mp4.disarm();

    let mut info = inspect_clip_file(&out_mp4, true);
    if info.duration_sec <= 0.0 {
        info.duration_sec = held_seconds;
    }
    info.bookmarks = resolve_saved_bookmarks(&held.bookmarks, part_end, info.duration_sec);
    info.has_separate_tracks = held.separate_tracks;
    let game_name = held
        .game
        .as_ref()
        .map(|g| g.display_name.clone())
        .unwrap_or_default();
    let sidecar = crate::clips_nle::ClipSidecarMeta {
        game_name: game_name.clone(),
        has_separate_tracks: held.separate_tracks,
        bookmarks: info.bookmarks.clone(),
        project: None,
    };
    let _ = crate::clips_nle::save_clip_sidecar(&info.path, &sidecar);
    if !game_name.is_empty() {
        info.game_name = game_name;
    }
    Ok(info)
}

fn unique_clip_path(out_dir: &Path, base_stem: &str) -> PathBuf {
    let first = out_dir.join(format!("{base_stem}.mp4"));
    if !first.exists() {
        return first;
    }
    for n in 2..=9999 {
        let cand = out_dir.join(format!("{base_stem}_{n}.mp4"));
        if !cand.exists() {
            return cand;
        }
    }
    out_dir.join(format!("{base_stem}_{}.mp4", next_unique_id()))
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

/// Reads the held stream from `pipe:0` and writes it as an ordinary MP4.
pub(crate) fn build_save_replay_ffmpeg_args(separate_tracks: bool, out_path: &Path) -> Vec<String> {
    let mut args: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "mp4",
        "-i",
        "pipe:0",
        "-map",
        "0",
        "-c",
        "copy",
    ]
    .map(String::from)
    .into();
    if separate_tracks {
        args.extend([
            "-metadata:s:a:0".into(),
            "title=Mix".into(),
            "-metadata:s:a:1".into(),
            "title=Game".into(),
            "-metadata:s:a:2".into(),
            "title=Mic".into(),
            "-disposition:a:0".into(),
            "default".into(),
            "-disposition:a:1".into(),
            "0".into(),
            "-disposition:a:2".into(),
            "0".into(),
        ]);
    }
    args.extend([
        "-movflags".into(),
        "+faststart".into(),
        out_path.to_string_lossy().into_owned(),
    ]);
    args
}

/// Builds the complete FFmpeg CLI argument list for Instant Replay capture: one fragmented MP4 on
/// `pipe:1` for every codec, cut five times a second so a clip ends when the shortcut is pressed.
/// The 3-track audio and any video filter share ONE `-filter_complex` (never together with `-vf`).
pub(crate) fn build_replay_ffmpeg_args(
    enc: &GpuEncoderInfo,
    mode: CapturePipelineMode,
    cfg: &ClipsConfig,
    capture: ReplayCaptureArgs,
) -> Vec<String> {
    let fps = if cfg.fps <= 30 { 30 } else { 60 };
    let (thread_args, lavfi_input, vf_opt) = capture;
    let include_sw_pix_fmt = !mode.is_zero_copy();
    let separate_tracks = is_separate_tracks_mode(cfg);
    let audio_ch = if separate_tracks { 4 } else { AUDIO_CH };

    let mut args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
    ];
    args.extend(thread_args);
    args.extend([
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        lavfi_input,
        "-f".into(),
        "s16le".into(),
        "-ar".into(),
        AUDIO_SR.to_string(),
        "-ac".into(),
        audio_ch.to_string(),
        "-i".into(),
        "pipe:0".into(),
    ]);

    if separate_tracks {
        if let Some(vf) = vf_opt {
            args.extend([
                "-filter_complex".into(),
                format!("[0:v]{vf}[vout];{AUDIO_3TRACK_FILTER_COMPLEX}"),
                "-map".into(),
                "[vout]".into(),
                "-map".into(),
                "[a_mix]".into(),
                "-map".into(),
                "[a_game]".into(),
                "-map".into(),
                "[a_mic]".into(),
            ]);
        } else {
            args.extend([
                "-filter_complex".into(),
                AUDIO_3TRACK_FILTER_COMPLEX.into(),
                "-map".into(),
                "0:v".into(),
                "-map".into(),
                "[a_mix]".into(),
                "-map".into(),
                "[a_game]".into(),
                "-map".into(),
                "[a_mic]".into(),
            ]);
        }
    } else {
        args.extend(["-map".into(), "0:v".into(), "-map".into(), "1:a".into()]);
        if let Some(vf) = vf_opt {
            args.extend(["-vf".into(), vf]);
        }
    }

    args.extend(build_video_encoder_args(
        enc,
        fps,
        &cfg.quality,
        include_sw_pix_fmt,
    ));

    if separate_tracks {
        args.extend([
            "-c:a".into(),
            "aac".into(),
            "-b:a:0".into(),
            "192k".into(),
            "-b:a:1".into(),
            "160k".into(),
            "-b:a:2".into(),
            "128k".into(),
            "-metadata:s:a:0".into(),
            "title=Mix".into(),
            "-metadata:s:a:1".into(),
            "title=Game".into(),
            "-metadata:s:a:2".into(),
            "title=Mic".into(),
            "-disposition:a:0".into(),
            "default".into(),
            "-disposition:a:1".into(),
            "0".into(),
            "-disposition:a:2".into(),
            "0".into(),
        ]);
    } else {
        args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "192k".into()]);
    }

    args.extend(
        [
            "-f",
            "mp4",
            "-movflags",
            "+frag_keyframe+empty_moov+default_base_moof",
            "-frag_duration",
            "200000",
            "-flush_packets",
            "1",
            "pipe:1",
        ]
        .map(String::from),
    );
    args
}

fn spawn_ffmpeg_replay(ffmpeg: &Path, args: &[String]) -> Result<Child, String> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(args);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start GPU clip recorder: {e}"))?;
    assign_child_to_kill_job(&child);
    Ok(child)
}

/// Why the replay stream ended before FFmpeg did.
enum StreamProblem {
    /// FFmpeg sent something unusable
    Unreadable(String),
    /// The buffer could not keep it (disk full, folder refused)
    NotKept(String),
}

/// Moves FFmpeg's output into the buffer until it ends or `stop` is set. Returning closes the pipe,
/// so FFmpeg never waits for a reader that is gone.
fn spawn_stream_reader(
    stdout: std::process::ChildStdout,
    buffer: Arc<Mutex<ReplayBuffer>>,
    stop: Arc<AtomicBool>,
) -> Option<JoinHandle<Result<(), StreamProblem>>> {
    thread::Builder::new()
        .name("jimpee-clip-stream".into())
        .spawn(move || {
            let mut pipe = stdout;
            let mut parser = FragmentParser::default();
            let mut chunk = vec![0u8; 256 * 1024];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 || stop.load(Ordering::Acquire) {
                    break;
                }
                let items = parser.push(&chunk[..n]).map_err(|e| {
                    StreamProblem::Unreadable(format!("The video could not be read: {e}"))
                })?;
                for item in items {
                    buffer.lock().push(item).map_err(StreamProblem::NotKept)?;
                }
            }
            Ok(())
        })
        .ok()
}

/// Continuously drains FFmpeg's stderr pipe into a bounded 4 KB tail ring buffer so Windows'
/// 4 KB anonymous pipe can NEVER fill up and deadlock FFmpeg / `stdin.write_all`.
fn spawn_bounded_stderr_drain(stderr: std::process::ChildStderr) -> Option<JoinHandle<String>> {
    thread::Builder::new()
        .name("jimpee-clip-stderr".into())
        .spawn(move || {
            let mut pipe = stderr;
            let mut ring: VecDeque<u8> = VecDeque::with_capacity(STDERR_RING_CAP);
            let mut buf = [0u8; 1024];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                for &b in &buf[..n] {
                    if ring.len() == STDERR_RING_CAP {
                        ring.pop_front();
                    }
                    ring.push_back(b);
                }
            }
            let bytes: Vec<u8> = ring.into_iter().collect();
            String::from_utf8_lossy(&bytes).trim().to_string()
        })
        .ok()
}

fn sleep_interruptible(
    dur: Duration,
    shared: &Mutex<RecorderShared>,
    wake_cv: &Condvar,
    stop_flag: &AtomicBool,
    want_active: &AtomicBool,
    restart_req: &AtomicBool,
    redetect_req: &AtomicBool,
) {
    let deadline = Instant::now() + dur;
    let mut guard = shared.lock();
    while !stop_flag.load(Ordering::Acquire)
        && want_active.load(Ordering::Acquire)
        && !restart_req.load(Ordering::Acquire)
        && !redetect_req.load(Ordering::Acquire)
    {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        wake_cv.wait_for(&mut guard, deadline - now);
    }
}

fn pop_samples_bulk(queue: &mut VecDeque<f32>, dst: &mut [f32]) {
    let needed = dst.len();
    let take = queue.len().min(needed);
    if take > 0 {
        let (s0, s1) = queue.as_slices();
        let n0 = s0.len().min(take);
        dst[..n0].copy_from_slice(&s0[..n0]);
        let rem = take - n0;
        if rem > 0 {
            dst[n0..take].copy_from_slice(&s1[..rem]);
        }
        queue.drain(..take);
    }
    if take < needed {
        dst[take..].fill(0.0);
    }
}

#[allow(clippy::too_many_arguments)]
fn mix_block_to_s16le(
    desk_q: &mut VecDeque<f32>,
    mic_q: &mut VecDeque<f32>,
    desk_buf: &mut [f32],
    mic_buf: &mut [f32],
    use_desk: bool,
    use_mic: bool,
    desk_vol: f32,
    mic_vol: f32,
    out_bytes: &mut [u8],
) {
    let n_samples = desk_buf.len().min(mic_buf.len()).min(out_bytes.len() / 2);
    let desk_slice = &mut desk_buf[..n_samples];
    let mic_slice = &mut mic_buf[..n_samples];

    if use_desk {
        pop_samples_bulk(desk_q, desk_slice);
    } else {
        let drop_n = desk_q.len().min(n_samples);
        if drop_n > 0 {
            desk_q.drain(..drop_n);
        }
        desk_slice.fill(0.0);
    }
    if use_mic {
        pop_samples_bulk(mic_q, mic_slice);
    } else {
        let drop_n = mic_q.len().min(n_samples);
        if drop_n > 0 {
            mic_q.drain(..drop_n);
        }
        mic_slice.fill(0.0);
    }

    for i in 0..n_samples {
        let mixed = (desk_slice[i] * desk_vol + mic_slice[i] * mic_vol).clamp(-1.0, 1.0);
        let le = ((mixed * 32767.0) as i16).to_le_bytes();
        out_bytes[i * 2] = le[0];
        out_bytes[i * 2 + 1] = le[1];
    }
}

/// Interleaves stereo desktop (`[desk_L, desk_R]`) and stereo mic (`[mic_L, mic_R]`) into
/// 4-channel `s16le` (`[desk_L, desk_R, mic_L, mic_R]` per frame) for 3-track recording.
#[allow(clippy::too_many_arguments)]
pub(crate) fn mix_4ch_block_to_s16le(
    desk_q: &mut VecDeque<f32>,
    mic_q: &mut VecDeque<f32>,
    desk_buf: &mut [f32],
    mic_buf: &mut [f32],
    use_desk: bool,
    use_mic: bool,
    desk_vol: f32,
    mic_vol: f32,
    out_bytes: &mut [u8],
) {
    let n_frames = (desk_buf.len() / 2)
        .min(mic_buf.len() / 2)
        .min(out_bytes.len() / 8);
    let n_stereo_samples = n_frames * 2;
    let desk_slice = &mut desk_buf[..n_stereo_samples];
    let mic_slice = &mut mic_buf[..n_stereo_samples];

    if use_desk {
        pop_samples_bulk(desk_q, desk_slice);
    } else {
        let drop_n = desk_q.len().min(n_stereo_samples);
        if drop_n > 0 {
            desk_q.drain(..drop_n);
        }
        desk_slice.fill(0.0);
    }
    if use_mic {
        pop_samples_bulk(mic_q, mic_slice);
    } else {
        let drop_n = mic_q.len().min(n_stereo_samples);
        if drop_n > 0 {
            mic_q.drain(..drop_n);
        }
        mic_slice.fill(0.0);
    }

    for f in 0..n_frames {
        let si = f * 2;
        let dl = (desk_slice[si] * desk_vol).clamp(-1.0, 1.0);
        let dr = (desk_slice[si + 1] * desk_vol).clamp(-1.0, 1.0);
        let ml = (mic_slice[si] * mic_vol).clamp(-1.0, 1.0);
        let mr = (mic_slice[si + 1] * mic_vol).clamp(-1.0, 1.0);

        let oi = f * 8;
        let b0 = ((dl * 32767.0) as i16).to_le_bytes();
        let b1 = ((dr * 32767.0) as i16).to_le_bytes();
        let b2 = ((ml * 32767.0) as i16).to_le_bytes();
        let b3 = ((mr * 32767.0) as i16).to_le_bytes();
        out_bytes[oi] = b0[0];
        out_bytes[oi + 1] = b0[1];
        out_bytes[oi + 2] = b1[0];
        out_bytes[oi + 3] = b1[1];
        out_bytes[oi + 4] = b2[0];
        out_bytes[oi + 5] = b2[1];
        out_bytes[oi + 6] = b3[0];
        out_bytes[oi + 7] = b3[1];
    }
}

fn publish_pipeline_summary(enc: &GpuEncoderInfo, mode: CapturePipelineMode) {
    let summary = if enc.codec.is_empty() {
        "Detecting GPU...".to_string()
    } else if enc.is_hardware {
        format!("{} ({}) · {}", enc.label, enc.codec, mode.label())
    } else {
        format!("{} ({})", enc.label, enc.codec)
    };
    *ACTIVE_PIPELINE_SUMMARY.lock() = Some(summary);
}

/// Which way to capture to use next, from how the previous attempts ended.
///
/// A way that never worked here is replaced by the next one. A way that did work is kept: when it
/// stops, the screen is what changed (a game switching display mode, a Windows permission prompt, a
/// locked session), and moving a game to the slower encoder for that would cost frame rate for good.
struct CaptureTries {
    mode: CapturePipelineMode,
    mode_works: bool,
    failures: u32,
    mode_failures: u32,
}

impl CaptureTries {
    fn new(mode: CapturePipelineMode) -> Self {
        Self {
            mode,
            mode_works: false,
            failures: 0,
            mode_failures: 0,
        }
    }

    /// FFmpeg stopped by itself, after sending some video or not. Returns how long to wait before
    /// trying again; `None` when there is no point.
    fn ended(&mut self, captured: bool, codec: &str, needs_scale: bool) -> Option<Duration> {
        if captured {
            self.mode_works = true;
            self.failures = 0;
            self.mode_failures = 0;
            return Some(Duration::from_millis(500));
        }
        self.failures += 1;
        self.mode_failures += 1;
        if !self.mode_works {
            // Zero-copy ways fail at once and for good on hybrid GPUs and older drivers
            if self.mode.is_zero_copy() || self.mode_failures >= 2 {
                if let Some(next) = self.mode.next_fallback(codec, needs_scale) {
                    self.mode = next;
                    self.mode_failures = 0;
                    if next != CapturePipelineMode::CpuFallback {
                        return Some(Duration::from_millis(250));
                    }
                }
            }
            if self.failures >= 8 {
                return None;
            }
        }
        let doubled = 500u64 << (self.failures - 1).min(4);
        Some(Duration::from_millis(doubled))
    }
}

/// Forgets the last minute and everything that goes with it.
fn free_replay(shared: &Mutex<RecorderShared>, buffer: &Mutex<ReplayBuffer>) {
    let mut sh = shared.lock();
    sh.clip_game = None;
    sh.capture_ended = None;
    sh.bookmarks.clear();
    sh.hotkeys.set_active(false);
    buffer.lock().clear();
}

/// Captures while it should, from its own thread, until the recorder stops.
///
/// The replay buffer outlives FFmpeg: when FFmpeg dies (a game leaving exclusive fullscreen does
/// that) the next one carries on in the same buffer. It starts empty again for a new game, a
/// settings change, or when nobody saved it in time.
#[allow(clippy::too_many_arguments)]
fn run_replay_supervisor(
    shared: Arc<Mutex<RecorderShared>>,
    buffer: Arc<Mutex<ReplayBuffer>>,
    wake_cv: Arc<Condvar>,
    want_active: Arc<AtomicBool>,
    restart_req: Arc<AtomicBool>,
    redetect_req: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    active_ffmpeg_pid: Arc<AtomicU32>,
    parts: RecorderParts,
) {
    let _com = ComGuard::init_mta();
    let mut probe = parts.probe;

    // Files left by a crash, or by the versions that always used the disk
    cleanup_buffer_dir(&parts.buffer_dir);
    let _ = fs::remove_dir(&parts.buffer_dir);
    let _ = fs::remove_dir_all(parts.buffer_dir.with_file_name("clips_snapshots"));

    // Non-blocking startup probe: populate GPU adapter & hardware encoder off the UI thread.
    let adapter_name = detected_gpu_adapter_name();
    let (init_codec, init_pref) = {
        let sh = shared.lock();
        (
            sh.config.video_codec.clone(),
            sh.config.encoder_preference.clone(),
        )
    };
    let mut detected_enc = detect_gpu_encoder_for_codec_and_pref(&init_codec, &init_pref);
    let mut tries = CaptureTries::new(CapturePipelineMode::initial_for(&detected_enc));
    {
        let mut sh = shared.lock();
        sh.gpu_adapter_name = adapter_name;
        sh.encoder = detected_enc.clone();
        sh.pipeline_mode = tries.mode;
        sh.probe_gen = sh.probe_gen.saturating_add(1);
    }
    publish_pipeline_summary(&detected_enc, tries.mode);

    let mut follower = GameFollower::default();
    // The next capture starts from an empty buffer instead of carrying on
    let mut fresh = true;
    // Capture cannot work for now: leave it alone until the next game or a settings change
    let mut gave_up = false;
    // The games a pop-up already spoke about since the last time none was open
    let mut told = Vec::new();

    while !stop_flag.load(Ordering::Acquire) {
        let mut just_redetected = false;
        if redetect_req.swap(false, Ordering::AcqRel) {
            restart_req.store(false, Ordering::Release);
            just_redetected = true;
            fresh = true;
            gave_up = false;
            free_replay(&shared, &buffer);
            let fresh_adapter = detected_gpu_adapter_name();
            let (codec, pref) = {
                let sh = shared.lock();
                (
                    sh.config.video_codec.clone(),
                    sh.config.encoder_preference.clone(),
                )
            };
            detected_enc = detect_gpu_encoder_for_codec_and_pref(&codec, &pref);
            tries = CaptureTries::new(CapturePipelineMode::initial_for(&detected_enc));
            {
                let mut sh = shared.lock();
                sh.gpu_adapter_name = fresh_adapter;
                sh.encoder = detected_enc.clone();
                sh.pipeline_mode = tries.mode;
                sh.last_error.clear();
                sh.probe_gen = sh.probe_gen.saturating_add(1);
            }
            publish_pipeline_summary(&detected_enc, tries.mode);
        }

        if !want_active.load(Ordering::Acquire) {
            follower.clear(&mut *probe);
            told.clear();
            fresh = true;
            gave_up = false;
            tries = CaptureTries::new(CapturePipelineMode::initial_for(&detected_enc));
            free_replay(&shared, &buffer);
            {
                let mut sh = shared.lock();
                sh.running = false;
                sh.waiting_for_game = false;
                sh.active_game = None;
                sh.last_error.clear();
                sh.pipeline_mode = tries.mode;
                // Sleep at 0 wakeups/sec until enabled, re-detected, or stopped
                while !stop_flag.load(Ordering::Acquire)
                    && !want_active.load(Ordering::Acquire)
                    && !redetect_req.load(Ordering::Acquire)
                {
                    wake_cv.wait(&mut sh);
                }
            }
            continue;
        }

        if !just_redetected && restart_req.swap(false, Ordering::AcqRel) {
            fresh = true;
            gave_up = false;
            free_replay(&shared, &buffer);
            let (codec, pref) = {
                let sh = shared.lock();
                (
                    sh.config.video_codec.clone(),
                    sh.config.encoder_preference.clone(),
                )
            };
            detected_enc = detect_gpu_encoder_for_codec_and_pref(&codec, &pref);
            tries = CaptureTries::new(CapturePipelineMode::initial_for(&detected_enc));
            {
                let mut sh = shared.lock();
                sh.encoder = detected_enc.clone();
                sh.pipeline_mode = tries.mode;
                sh.last_error.clear();
                sh.probe_gen = sh.probe_gen.saturating_add(1);
            }
            publish_pipeline_summary(&detected_enc, tries.mode);
        }

        let cfg = shared.lock().config.clone();
        let game = follower.poll(Instant::now(), &mut *probe, &cfg);
        let waiting = cfg.replay_mode == ReplayMode::WhileGameOpen && game.is_none();
        if waiting {
            // Whatever comes next is a new game: a new buffer and a new chance for the GPU
            told.clear();
            fresh = true;
            gave_up = false;
            tries = CaptureTries::new(CapturePipelineMode::initial_for(&detected_enc));
        }
        let too_late_to_save = {
            let mut sh = shared.lock();
            sh.waiting_for_game = waiting;
            sh.active_game = game.clone();
            sh.capture_ended.is_some()
                && sh
                    .time_left_to_save(Instant::now(), parts.save_after_close)
                    .is_none()
        };
        if too_late_to_save {
            fresh = true;
            free_replay(&shared, &buffer);
        }
        if waiting || gave_up {
            sleep_interruptible(
                parts.poll,
                &shared,
                &wake_cv,
                &stop_flag,
                &want_active,
                &restart_req,
                &redetect_req,
            );
            continue;
        }

        let installed = || check_studio_tools().ffmpeg_path;
        let Some(ffmpeg) = parts.ffmpeg.clone().or_else(installed) else {
            shared.lock().last_error =
                "FFmpeg is required for Instant Replay (install in Studio tab).".into();
            gave_up = true;
            continue;
        };

        // Re-check if FFmpeg was just installed and we previously had "FFmpeg not installed"
        if detected_enc.label == "FFmpeg not installed" {
            let (codec, pref) = {
                let sh = shared.lock();
                (
                    sh.config.video_codec.clone(),
                    sh.config.encoder_preference.clone(),
                )
            };
            detected_enc = detect_gpu_encoder_for_codec_and_pref(&codec, &pref);
            tries = CaptureTries::new(CapturePipelineMode::initial_for(&detected_enc));
            {
                let mut sh = shared.lock();
                sh.encoder = detected_enc.clone();
                sh.pipeline_mode = tries.mode;
                sh.probe_gen = sh.probe_gen.saturating_add(1);
            }
            publish_pipeline_summary(&detected_enc, tries.mode);
        }

        let active_enc = if tries.mode == CapturePipelineMode::CpuFallback {
            cpu_fallback_encoder()
        } else {
            detected_enc.clone()
        };

        let (desktop_dev, mic_dev) = {
            let mut sh = shared.lock();
            sh.encoder = active_enc.clone();
            sh.pipeline_mode = tries.mode;
            (sh.desktop_device_id.clone(), sh.mic_device_id.clone())
        };
        let separate_tracks_active = is_separate_tracks_mode(&cfg);
        publish_pipeline_summary(&active_enc, tries.mode);

        let filmed = monitor_to_film(game.as_ref());
        let screen = Screen::find(filmed);
        let needs_scale =
            compute_scaled_dimensions(screen.width, screen.height, cfg.max_height).is_some();
        let capture = match &parts.video_source {
            Some(source) => (Vec::new(), source(filmed), None),
            None => build_replay_capture_args(
                &active_enc,
                tries.mode,
                if cfg.fps <= 30 { 30 } else { 60 },
                cfg.max_height,
                &screen,
            ),
        };
        log::info!("Instant Replay films {screen:?} with {}", capture.1);
        let ffmpeg_args = build_replay_ffmpeg_args(&active_enc, tries.mode, &cfg, capture);

        // Open WASAPI audio capture BEFORE spawning FFmpeg so audio starts aligned with video capture
        #[cfg(windows)]
        let mut desktop_cap = if cfg.capture_desktop_audio {
            WasapiStreamCapture::open(true, desktop_dev.as_deref())
        } else {
            None
        };
        #[cfg(windows)]
        let mut mic_cap = if cfg.capture_mic_audio {
            WasapiStreamCapture::open(false, mic_dev.as_deref())
        } else {
            None
        };

        let mut child = match spawn_ffmpeg_replay(&ffmpeg, &ffmpeg_args) {
            Ok(c) => c,
            Err(e) => {
                shared.lock().last_error = e;
                sleep_interruptible(
                    Duration::from_secs(2),
                    &shared,
                    &wake_cv,
                    &stop_flag,
                    &want_active,
                    &restart_req,
                    &redetect_req,
                );
                continue;
            }
        };
        active_ffmpeg_pid.store(child.id(), Ordering::Release);

        // Drain stderr on a dedicated bounded thread so the 4 KB Windows pipe NEVER deadlocks
        let stderr_handle = child.stderr.take().and_then(spawn_bounded_stderr_drain);

        let mut stdin = match child.stdin.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                active_ffmpeg_pid.store(0, Ordering::Release);
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                continue;
            }
        };

        let session_started = Instant::now();
        if fresh {
            free_replay(&shared, &buffer);
            *buffer.lock() = new_replay_buffer(&cfg, &parts.buffer_dir);
            fresh = false;
        }
        let captured_before = buffer.lock().captured_seconds();
        let captured = || buffer.lock().captured_seconds() - captured_before >= 1.0;
        let stop_reading = Arc::new(AtomicBool::new(false));
        let reader = child
            .stdout
            .take()
            .and_then(|out| spawn_stream_reader(out, buffer.clone(), stop_reading.clone()));
        {
            let mut sh = shared.lock();
            if let Some(ended) = sh.capture_ended.take() {
                // Bookmarks count back from the end of the clip, which has no trace of the pause
                let pause = session_started.saturating_duration_since(ended);
                for (at, _) in &mut sh.bookmarks {
                    *at += pause;
                }
            }
            sh.running = true;
            sh.clip_game = game;
            sh.clip_separate_tracks = separate_tracks_active;
            if tries.failures == 0 {
                sh.last_error.clear();
            }
        }

        let n_samples = BLOCK_FRAMES * AUDIO_CH;
        let mut desk_q: VecDeque<f32> = VecDeque::with_capacity(n_samples * 4);
        let mut mic_q: VecDeque<f32> = VecDeque::with_capacity(n_samples * 4);
        let max_q = n_samples * 4; // cap 160 ms max audio queue
        let mut desk_buf = vec![0.0_f32; n_samples];
        let mut mic_buf = vec![0.0_f32; n_samples];
        let mut pcm_bytes = if separate_tracks_active {
            vec![0u8; BLOCK_FRAMES * 4 * 2]
        } else {
            vec![0u8; n_samples * 2]
        };

        // Flush any pre-spawn WASAPI samples so initial A/V offset stays tight
        #[cfg(windows)]
        {
            if let Some(d) = &desktop_cap {
                let _ = d.drain_into(&mut desk_q, max_q);
                desk_q.clear();
            }
            if let Some(m) = &mic_cap {
                let _ = m.drain_into(&mut mic_q, max_q);
                mic_q.clear();
            }
        }

        let mut next_tick = Instant::now();
        let mut last_reopen_try = Instant::now();
        let mut last_game_poll = Instant::now();
        let mut pipe_ok = true;

        while !stop_flag.load(Ordering::Acquire)
            && want_active.load(Ordering::Acquire)
            && !restart_req.load(Ordering::Acquire)
            && !redetect_req.load(Ordering::Acquire)
            && pipe_ok
        {
            let now = Instant::now();
            if now < next_tick {
                let rem = next_tick - now;
                thread::sleep(rem.min(Duration::from_millis(20)));
                continue;
            }

            if reader.as_ref().is_none_or(|r| r.is_finished()) {
                pipe_ok = false;
                break;
            }

            // Read Copy config scalars only — zero String heap clones on the hot audio tick!
            let (desk_vol, mic_vol, use_desk, use_mic, popup) = {
                let sh = shared.lock();
                if !sh.hotkeys.is_active() && buffer.lock().buffered_seconds() > 0.0 {
                    sh.hotkeys.set_active(true);
                }
                (
                    sh.config.desktop_volume.clamp(0.0, 1.5),
                    sh.config.mic_volume.clamp(0.0, 1.5),
                    sh.config.capture_desktop_audio,
                    sh.config.capture_mic_audio,
                    recording_popup(&sh, &mut told),
                )
            };
            if let Some((title, text)) = popup {
                (parts.show_popup)(&title, &text);
            }

            if last_game_poll.elapsed() >= parts.poll {
                last_game_poll = Instant::now();
                let cfg = shared.lock().config.clone();
                let game = follower.poll(Instant::now(), &mut *probe, &cfg);
                if cfg.replay_mode == ReplayMode::WhileGameOpen && game.is_none() {
                    break;
                }
                if monitor_to_film(game.as_ref()) != filmed {
                    // Carries on in the same buffer. What worked on a screen may not on another.
                    tries = CaptureTries::new(CapturePipelineMode::initial_for(&detected_enc));
                    break;
                }
                let back = tries.mode_works && tries.failures > 0 && captured();
                let mut sh = shared.lock();
                if back {
                    tries.failures = 0;
                    sh.last_error.clear();
                }
                prune_expired_bookmarks(&mut sh.bookmarks, cfg.buffer_seconds, last_game_poll);
                sh.active_game = game.clone();
                sh.clip_game = game;
            }

            // Auto-recover if a headset/mic was unplugged or newly enabled (only clones device IDs once/sec when needed)
            #[cfg(windows)]
            if last_reopen_try.elapsed() >= Duration::from_secs(1)
                && ((use_desk && desktop_cap.is_none()) || (use_mic && mic_cap.is_none()))
            {
                let (cur_desk_dev, cur_mic_dev) = {
                    let sh = shared.lock();
                    (sh.desktop_device_id.clone(), sh.mic_device_id.clone())
                };
                if use_desk && desktop_cap.is_none() {
                    desktop_cap = WasapiStreamCapture::open(true, cur_desk_dev.as_deref());
                }
                if use_mic && mic_cap.is_none() {
                    mic_cap = WasapiStreamCapture::open(false, cur_mic_dev.as_deref());
                }
                last_reopen_try = Instant::now();
            }
            #[cfg(not(windows))]
            let _ = &mut last_reopen_try;

            // Drift-free 40ms catch-up (up to 12 blocks = 480 ms on OS stalls) so raw PCM sample
            // count on pipe:0 stays locked to capture wall-clock instead of silently skipping ahead.
            let mut blocks_written = 0usize;
            while next_tick <= now && blocks_written < 12 {
                #[cfg(windows)]
                {
                    if let Some(d) = &desktop_cap {
                        if !d.drain_into(&mut desk_q, max_q) {
                            desktop_cap = None;
                            desk_q.clear();
                            last_reopen_try = Instant::now();
                        }
                    }
                    if let Some(m) = &mic_cap {
                        if !m.drain_into(&mut mic_q, max_q) {
                            mic_cap = None;
                            mic_q.clear();
                            last_reopen_try = Instant::now();
                        }
                    }
                }

                if separate_tracks_active {
                    mix_4ch_block_to_s16le(
                        &mut desk_q,
                        &mut mic_q,
                        &mut desk_buf,
                        &mut mic_buf,
                        use_desk,
                        use_mic,
                        desk_vol,
                        mic_vol,
                        &mut pcm_bytes,
                    );
                } else {
                    mix_block_to_s16le(
                        &mut desk_q,
                        &mut mic_q,
                        &mut desk_buf,
                        &mut mic_buf,
                        use_desk,
                        use_mic,
                        desk_vol,
                        mic_vol,
                        &mut pcm_bytes,
                    );
                }

                if stdin.write_all(&pcm_bytes).is_err() {
                    pipe_ok = false;
                    break;
                }
                next_tick += Duration::from_millis(BLOCK_MS);
                blocks_written += 1;
            }

            if next_tick + Duration::from_millis(500) < now {
                next_tick = now + Duration::from_millis(BLOCK_MS);
            }
        }

        // Nothing after this moment belongs in a clip. With both its pipes closed FFmpeg stops.
        let ended = Instant::now();
        stop_reading.store(true, Ordering::Release);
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
        active_ffmpeg_pid.store(0, Ordering::Release);

        let stderr_tail = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        let problem = match reader.map(|r| r.join()) {
            Some(Ok(result)) => result.err(),
            _ => Some(StreamProblem::Unreadable("The video reader stopped".into())),
        };
        if stop_flag.load(Ordering::Acquire) {
            // Before saying it stopped: quitting waits for that, and no file may stay behind
            free_replay(&shared, &buffer);
        }
        {
            let mut sh = shared.lock();
            sh.running = false;
            sh.capture_ended = Some(ended);
        }

        if let Some(StreamProblem::NotKept(error)) = &problem {
            shared.lock().last_error = error.clone();
            gave_up = true;
            continue;
        }

        if !pipe_ok
            && want_active.load(Ordering::Relaxed)
            && !stop_flag.load(Ordering::Relaxed)
            && !restart_req.load(Ordering::Relaxed)
            && !redetect_req.load(Ordering::Relaxed)
        {
            let last_line = stderr_tail
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .map(|l| l.trim().to_string())
                .or(match problem {
                    Some(StreamProblem::Unreadable(error)) => Some(error),
                    _ => None,
                })
                .unwrap_or_else(|| "FFmpeg replay process exited unexpectedly".into());

            let mode_before = tries.mode;
            let wait = tries.ended(captured(), &detected_enc.codec, needs_scale);
            let message = if wait.is_none() {
                Some(format!(
                    "Instant Replay paused after repeated errors: {last_line}"
                ))
            } else if tries.mode_works {
                // Usually over in a few seconds: only worth a word when it lasts
                (tries.failures >= 4).then(|| {
                    format!("The screen cannot be captured right now, trying again: {last_line}")
                })
            } else if tries.mode == mode_before {
                Some(format!("Replay capture error: {last_line}"))
            } else {
                (tries.mode == CapturePipelineMode::CpuFallback).then(|| {
                    format!(
                        "GPU encoder ({}) failed ({last_line}); switching to CPU x264 fallback.",
                        active_enc.label
                    )
                })
            };
            if let Some(message) = message {
                shared.lock().last_error = message;
            }
            match wait {
                Some(wait) => sleep_interruptible(
                    wait,
                    &shared,
                    &wake_cv,
                    &stop_flag,
                    &want_active,
                    &restart_req,
                    &redetect_req,
                ),
                None => gave_up = true,
            }
        }
    }

    follower.clear(&mut *probe);
    free_replay(&shared, &buffer);
}

/// The game's screen, or the main one when no game is open.
fn monitor_to_film(game: Option<&ActiveGameInfo>) -> MonitorId {
    game.map(|g| g.monitor)
        .filter(|monitor| *monitor != 0)
        .unwrap_or_else(primary_monitor)
}

/// What to say, once, when a game starts being recorded: a title and a line of text.
fn recording_popup(sh: &RecorderShared, told: &mut Vec<String>) -> Option<(String, String)> {
    let game = sh.clip_game.as_ref()?;
    if sh.config.replay_mode != ReplayMode::WhileGameOpen
        || !sh.hotkeys.is_active()
        || told.contains(&game.exe_name)
    {
        return None;
    }
    told.push(game.exe_name.clone());
    if !sh.config.show_ready_overlay {
        return None;
    }
    let keys = sh.config.save_hotkey.trim();
    let text = if keys.is_empty() || sh.hotkeys.taken().iter().any(|taken| taken == keys) {
        "Sauvegarde tes clips depuis JIMPEE".to_string()
    } else {
        let kept = match sh.config.buffer_seconds {
            60 => "la dernière minute".to_string(),
            seconds if seconds % 60 == 0 => format!("les {} dernières minutes", seconds / 60),
            seconds => format!("les {seconds} dernières secondes"),
        };
        format!("{keys} pour garder {kept}")
    };
    Some((format!("Enregistrement · {}", game.display_name), text))
}

// ============================================================================
// Clip Gallery, Thumbnails & 1-Click Discord (< 10 MB) GPU Compressor
// ============================================================================

/// Formats local wall-clock time as `YYYYMMDD_HHMMSS` using Win32 `GetLocalTime` (< 1 µs,
/// zero PowerShell subprocess spawn on the clip-save hot path).
fn format_local_timestamp() -> String {
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemInformation::GetLocalTime;
        let st = unsafe { GetLocalTime() };
        format!(
            "{:04}{:02}{:02}_{:02}{:02}{:02}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
        )
    }
    #[cfg(not(windows))]
    {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        format!("{secs}")
    }
}

/// Parses `Duration: HH:MM:SS.xx` from `ffmpeg -i` stderr output as a fallback when `ffprobe.exe` is missing.
pub(crate) fn parse_ffmpeg_duration_stderr(stderr: &str) -> Option<f32> {
    let idx = stderr.find("Duration:")?;
    let rest = stderr[idx + "Duration:".len()..].trim_start();
    let token = rest.split([',', ' ', '\r', '\n']).next()?;
    let mut parts = token.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    let total = h * 3600.0 + m * 60.0 + s;
    if total.is_finite() && total > 0.0 {
        Some(total as f32)
    } else {
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClipMetaEntry {
    size_bytes: u64,
    modified_epoch: u64,
    duration_sec: f32,
}

static CLIP_META_CACHE: Mutex<Option<HashMap<String, ClipMetaEntry>>> = Mutex::new(None);

fn clip_meta_cache_path() -> PathBuf {
    clips_thumbs_dir().join("meta_cache.json")
}

fn ensure_meta_cache_loaded(guard: &mut Option<HashMap<String, ClipMetaEntry>>) {
    if guard.is_some() {
        return;
    }
    let loaded = fs::read_to_string(clip_meta_cache_path())
        .ok()
        .and_then(|s| serde_json::from_str::<HashMap<String, ClipMetaEntry>>(&s).ok())
        .unwrap_or_default();
    *guard = Some(loaded);
}

fn persist_meta_cache(map: &mut HashMap<String, ClipMetaEntry>) {
    if map.len() > META_CACHE_MAX_ENTRIES {
        // Keep newest entries by modified_epoch
        let mut keys: Vec<(u64, String)> = map
            .iter()
            .map(|(k, v)| (v.modified_epoch, k.clone()))
            .collect();
        keys.sort_by_key(|(m, _)| std::cmp::Reverse(*m));
        let keep: std::collections::HashSet<String> = keys
            .into_iter()
            .take(META_CACHE_MAX_ENTRIES)
            .map(|(_, k)| k)
            .collect();
        map.retain(|k, _| keep.contains(k));
    }
    if let Ok(json) = serde_json::to_string(map) {
        let final_path = clip_meta_cache_path();
        let tmp_path = final_path.with_extension(format!("json.tmp.{}", next_unique_id()));
        if fs::write(&tmp_path, json).is_ok() {
            let _ = fs::rename(&tmp_path, &final_path);
            let _ = fs::remove_file(&tmp_path);
        }
    }
}

fn lookup_cached_duration(path: &str, size_bytes: u64, modified_epoch: u64) -> Option<f32> {
    let mut guard = CLIP_META_CACHE.lock();
    ensure_meta_cache_loaded(&mut guard);
    guard.as_ref().and_then(|m| {
        m.get(path)
            .filter(|e| {
                e.size_bytes == size_bytes
                    && e.modified_epoch == modified_epoch
                    && e.duration_sec.is_finite()
                    && e.duration_sec > 0.0
            })
            .map(|e| e.duration_sec)
    })
}

fn store_cached_duration(
    path: &str,
    size_bytes: u64,
    modified_epoch: u64,
    duration_sec: f32,
    flush_now: bool,
) {
    if !duration_sec.is_finite() || duration_sec <= 0.0 {
        return;
    }
    let mut guard = CLIP_META_CACHE.lock();
    ensure_meta_cache_loaded(&mut guard);
    if let Some(map) = guard.as_mut() {
        map.insert(
            path.to_string(),
            ClipMetaEntry {
                size_bytes,
                modified_epoch,
                duration_sec,
            },
        );
        if flush_now {
            persist_meta_cache(map);
        }
    }
}

fn flush_meta_cache_to_disk() {
    let mut guard = CLIP_META_CACHE.lock();
    if let Some(map) = guard.as_mut() {
        persist_meta_cache(map);
    }
}

fn evict_cached_duration(path: &str) {
    let mut guard = CLIP_META_CACHE.lock();
    if let Some(map) = guard.as_mut() {
        if map.remove(path).is_some() {
            persist_meta_cache(map);
        }
    }
}

fn probe_duration_with_tools(
    path: &Path,
    ffprobe: Option<&Path>,
    ffmpeg: Option<&Path>,
) -> Option<f32> {
    if let Some(ffprobe) = ffprobe {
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
        if let Some(d) = run_cmd_output_in_job(&mut cmd)
            .ok()
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .parse::<f32>()
                    .ok()
            })
            .filter(|d| d.is_finite() && *d > 0.0)
        {
            return Some(d);
        }
    }

    // Fallback: parse `Duration: HH:MM:SS.xx` from `ffmpeg -i` stderr when ffprobe.exe is absent
    let ffmpeg = ffmpeg?;
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-i", &path.to_string_lossy()]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = run_cmd_output_in_job(&mut cmd).ok()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    parse_ffmpeg_duration_stderr(&stderr)
}

fn probe_duration_opt(path: &Path) -> Option<f32> {
    let ffprobe = find_ffprobe_path();
    let ffmpeg = check_studio_tools().ffmpeg_path;
    probe_duration_with_tools(path, ffprobe.as_deref(), ffmpeg.as_deref())
}

fn thumb_cache_key(mp4_path: &Path) -> Option<PathBuf> {
    let stem = mp4_path.file_stem()?.to_str()?;
    let meta = fs::metadata(mp4_path).ok();
    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mtime = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in size.to_le_bytes().into_iter().chain(mtime.to_le_bytes()) {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Some(clips_thumbs_dir().join(format!("{stem}_{:08x}.png", (hash ^ (hash >> 32)) as u32)))
}

fn ensure_clip_thumbnail_with_ffmpeg(
    mp4_path: &Path,
    duration_sec: f32,
    ffmpeg: Option<&Path>,
) -> Option<String> {
    let thumb = thumb_cache_key(mp4_path)?;
    if thumb.exists() {
        return Some(thumb.to_string_lossy().to_string());
    }
    let ffmpeg = ffmpeg?;
    let seek = (duration_sec * 0.25).clamp(0.0, 5.0);
    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-threads",
        "2",
        "-ss",
        &format!("{seek:.2}"),
        "-i",
        &mp4_path.to_string_lossy(),
        "-an",
        "-frames:v",
        "1",
        "-vf",
        "scale=320:180:force_original_aspect_ratio=decrease:flags=fast_bilinear,pad=320:180:(ow-iw)/2:(oh-ih)/2:color=#111318",
        &thumb.to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if run_cmd_output_in_job(&mut cmd).is_ok_and(|o| o.status.success()) && thumb.exists() {
        Some(thumb.to_string_lossy().to_string())
    } else {
        None
    }
}

pub fn ensure_clip_thumbnail(mp4_path: &Path, duration_sec: f32) -> Option<String> {
    let ffmpeg = check_studio_tools().ffmpeg_path;
    ensure_clip_thumbnail_with_ffmpeg(mp4_path, duration_sec, ffmpeg.as_deref())
}

fn is_discord_clip_name(stem: &str) -> bool {
    let lower = stem.to_ascii_lowercase();
    lower.ends_with("_discord") || lower.contains("_discord_")
}

fn starts_with_clip_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    // Matches `YYYY-MM-DD_HH-MM-SS` (19 bytes)
    let is_dashed = b.len() >= 19
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && b[10] == b'_'
        && b[11..13].iter().all(u8::is_ascii_digit)
        && b[13] == b'-'
        && b[14..16].iter().all(u8::is_ascii_digit)
        && b[16] == b'-'
        && b[17..19].iter().all(u8::is_ascii_digit);
    if is_dashed {
        return true;
    }
    // Matches `YYYYMMDD_HHMMSS` (15 bytes)
    b.len() >= 15
        && b[0..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'_'
        && b[9..15].iter().all(u8::is_ascii_digit)
}

/// Infers a human-readable game name from clip filenames prefixed as `{Game}_{timestamp}`
/// (supporting both `YYYY-MM-DD_HH-MM-SS` and `YYYYMMDD_HHMMSS`), returning empty string for
/// generic `JIMPEE_Clip_...` files or unrecognized stems.
pub(crate) fn infer_game_name_from_filename(stem: &str) -> String {
    for (idx, ch) in stem.char_indices() {
        if ch == '_' && idx > 0 {
            let rest = &stem[idx + 1..];
            if starts_with_clip_timestamp(rest) {
                let prefix = stem[..idx].trim_matches('_');
                let lower = prefix.to_ascii_lowercase();
                if prefix.is_empty()
                    || lower == "jimpee_clip"
                    || lower == "jimpee"
                    || lower == "clip"
                {
                    return String::new();
                }
                return prefix
                    .replace('_', " ")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
            }
        }
    }
    String::new()
}

fn inspect_clip_file_with_tools(
    path: &Path,
    generate_thumb: bool,
    ffprobe: Option<&Path>,
    ffmpeg: Option<&Path>,
    flush_cache_now: bool,
) -> (SavedClipInfo, bool) {
    let meta = fs::metadata(path).ok();
    let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let modified_epoch = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path_str = path.to_string_lossy().to_string();
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Clip")
        .to_string();

    let mut cache_dirty = false;
    let duration_sec =
        if let Some(cached) = lookup_cached_duration(&path_str, size_bytes, modified_epoch) {
            cached
        } else if let Some(probed) = probe_duration_with_tools(path, ffprobe, ffmpeg) {
            store_cached_duration(
                &path_str,
                size_bytes,
                modified_epoch,
                probed,
                flush_cache_now,
            );
            cache_dirty = true;
            probed
        } else {
            0.0
        };

    let thumb_path = if generate_thumb {
        ensure_clip_thumbnail_with_ffmpeg(path, duration_sec, ffmpeg)
    } else if let Some(cand) = thumb_cache_key(path) {
        if cand.exists() {
            Some(cand.to_string_lossy().to_string())
        } else {
            ensure_clip_thumbnail_with_ffmpeg(path, duration_sec, ffmpeg)
        }
    } else {
        None
    };
    let is_discord_compressed = is_discord_clip_name(&name);
    let sidecar = crate::clips_nle::load_clip_sidecar(&path_str);
    let game_name = if !sidecar.game_name.trim().is_empty() {
        sidecar.game_name.trim().to_string()
    } else {
        infer_game_name_from_filename(&name)
    };

    (
        SavedClipInfo {
            path: path_str,
            name,
            duration_sec,
            size_bytes,
            modified_epoch,
            thumb_path,
            is_discord_compressed,
            game_name,
            has_separate_tracks: sidecar.has_separate_tracks,
            bookmarks: sidecar.bookmarks,
        },
        cache_dirty,
    )
}

fn inspect_clip_file(path: &Path, generate_thumb: bool) -> SavedClipInfo {
    let ffprobe = find_ffprobe_path();
    let ffmpeg = check_studio_tools().ffmpeg_path;
    inspect_clip_file_with_tools(
        path,
        generate_thumb,
        ffprobe.as_deref(),
        ffmpeg.as_deref(),
        true,
    )
    .0
}

/// Lists all saved `.mp4` clips in the Clips folder, newest first, with cached duration metadata
/// and auto-generated thumbnails (0 `ffprobe` spawns for unchanged clips).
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
                && !p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with('.'))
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

    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let ffprobe = find_ffprobe_path();
    let ffmpeg = check_studio_tools().ffmpeg_path;
    let mut any_dirty = false;
    let list: Vec<SavedClipInfo> = files
        .into_iter()
        .take(40)
        .map(|(_, p)| {
            let (info, dirty) = inspect_clip_file_with_tools(
                &p,
                false,
                ffprobe.as_deref(),
                ffmpeg.as_deref(),
                false,
            );
            any_dirty |= dirty;
            info
        })
        .collect();
    if any_dirty {
        flush_meta_cache_to_disk();
    }
    list
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DiscordBitratePlan {
    pub video_kbps: u32,
    pub max_kbps: u32,
    pub buf_kbps: u32,
    pub audio_kbps: u32,
    pub max_height: Option<u32>,
}

/// Computes a strict size-budgeted video/audio bitrate & resolution plan for Discord uploads.
/// Never clamps `video_kbps` above the feasible budget, preventing size-limit overshoots on long clips.
pub(crate) fn compute_discord_bitrate_plan(
    dur_sec: f32,
    target_mib: f32,
    max_video_kbps: u32,
) -> Result<DiscordBitratePlan, String> {
    if !dur_sec.is_finite() || dur_sec <= 0.0 {
        return Err("Invalid clip duration for Discord compression.".into());
    }
    let dur = dur_sec.max(0.5);
    let total_kbps = (target_mib * 8192.0) / dur;
    let audio_kbps: u32 = if total_kbps < 260.0 {
        48
    } else if dur > 90.0 || total_kbps < 500.0 {
        64
    } else if target_mib >= 40.0 && total_kbps >= 1200.0 {
        128
    } else {
        96
    };

    let raw_video_kbps = total_kbps - audio_kbps as f32;
    if raw_video_kbps < 100.0 {
        return Err(format!(
            "Clip ({dur:.0}s) is too long to compress cleanly under {:.0} MB — trim it shorter or pick a higher Discord tier.",
            target_mib.ceil()
        ));
    }

    let video_kbps = (raw_video_kbps.floor() as u32).clamp(100, max_video_kbps.max(100));
    let max_kbps = ((video_kbps as f32) * 1.05).round().max(video_kbps as f32) as u32;
    let buf_kbps = video_kbps;
    let max_height = if video_kbps < 450 {
        Some(360)
    } else if video_kbps < 900 {
        Some(480)
    } else if video_kbps < 2200 {
        Some(720)
    } else {
        None
    };

    Ok(DiscordBitratePlan {
        video_kbps,
        max_kbps,
        buf_kbps,
        audio_kbps,
        max_height,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_size_capped_encode(
    ffmpeg: &Path,
    src_path: &str,
    trim: Option<(f32, f32)>,
    enc: &GpuEncoderInfo,
    plan: DiscordBitratePlan,
    tmp_out: &Path,
) -> Result<(), String> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-threads", "4"]);
    if let Some((s0, dur)) = trim {
        cmd.args(["-ss", &format!("{s0:.3}"), "-t", &format!("{dur:.3}")]);
    }
    cmd.args(["-i", src_path]);
    if let Some(h) = plan.max_height {
        cmd.args([
            "-vf",
            &format!("scale=-2:'min({h},ih)':flags=fast_bilinear"),
        ]);
    }
    // Size-capped encodes intentionally omit NVENC `-cq` so bitrate respects `-b:v`/`-maxrate`
    // even on high-motion gameplay clips. Hardware encoders use `nv12` (still emits standard
    // H.264 4:2:0 `yuv420p` bitstream for Discord, avoids CPU conversion, and fixes QSV!).
    match enc.codec.as_str() {
        "h264_nvenc" => {
            cmd.args([
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p5",
                "-rc",
                "vbr",
                "-b:v",
                &format!("{}k", plan.video_kbps),
                "-maxrate",
                &format!("{}k", plan.max_kbps),
                "-bufsize",
                &format!("{}k", plan.buf_kbps),
                "-pix_fmt",
                "nv12",
            ]);
        }
        "h264_amf" => {
            cmd.args([
                "-c:v",
                "h264_amf",
                "-usage",
                "transcoding",
                "-quality",
                "balanced",
                "-profile",
                "high",
                "-rc",
                "vbr_peak",
                "-b:v",
                &format!("{}k", plan.video_kbps),
                "-maxrate",
                &format!("{}k", plan.max_kbps),
                "-bufsize",
                &format!("{}k", plan.buf_kbps),
                "-bf",
                "0",
                "-async_depth",
                "4",
                "-pix_fmt",
                "nv12",
            ]);
        }
        "h264_qsv" => {
            cmd.args([
                "-c:v",
                "h264_qsv",
                "-preset",
                "veryfast",
                "-b:v",
                &format!("{}k", plan.video_kbps),
                "-maxrate",
                &format!("{}k", plan.max_kbps),
                "-bufsize",
                &format!("{}k", plan.buf_kbps),
                "-pix_fmt",
                "nv12",
            ]);
        }
        _ => {
            cmd.args([
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-b:v",
                &format!("{}k", plan.video_kbps),
                "-maxrate",
                &format!("{}k", plan.max_kbps),
                "-bufsize",
                &format!("{}k", plan.buf_kbps),
                "-pix_fmt",
                "yuv420p",
            ]);
        }
    }
    cmd.args([
        "-c:a",
        "aac",
        "-b:a",
        &format!("{}k", plan.audio_kbps),
        "-movflags",
        "+faststart",
        &tmp_out.to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = run_cmd_output_in_job(&mut cmd).map_err(|e| format!("Clip encode failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "FFmpeg compression failed.".into()
        } else {
            err
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn encode_under_size_limit(
    ffmpeg: &Path,
    src_path: &str,
    trim: Option<(f32, f32)>,
    enc: &GpuEncoderInfo,
    mut plan: DiscordBitratePlan,
    limit_bytes: u64,
    tmp_out: &Path,
) -> Result<(), String> {
    let mut active_enc = enc.clone();
    let res = run_size_capped_encode(ffmpeg, src_path, trim, &active_enc, plan, tmp_out);
    if res.is_err() && active_enc.is_hardware {
        active_enc = cpu_fallback_encoder();
        run_size_capped_encode(ffmpeg, src_path, trim, &active_enc, plan, tmp_out)?;
    } else {
        res?;
    }

    // Verify encoded file size against Discord limit; if slightly oversized, retry once at 0.85x bitrate
    if let Ok(meta) = fs::metadata(tmp_out) {
        if meta.len() >= limit_bytes && meta.len() > 0 {
            let ratio = (limit_bytes as f64 / meta.len() as f64) * 0.85;
            let retry_video = ((plan.video_kbps as f64 * ratio).floor() as u32).max(100);
            if retry_video < plan.video_kbps {
                plan.video_kbps = retry_video;
                plan.max_kbps = ((retry_video as f32) * 1.02).round() as u32;
                plan.buf_kbps = retry_video;
                if retry_video < 450 {
                    plan.max_height = Some(360);
                } else if retry_video < 900 {
                    plan.max_height = Some(480);
                }
                let _ = run_size_capped_encode(ffmpeg, src_path, trim, &active_enc, plan, tmp_out);
            }
        }
    }
    Ok(())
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

    let dur = probe_duration_opt(src)
        .ok_or_else(|| "Could not determine clip duration (ffprobe/ffmpeg failed).".to_string())?;
    // Reserve 0.85 MiB safety headroom for MP4 muxing & VBR peaks so output is strictly < max_mb
    let target_mib = (max_mb - 0.85).max(1.5);
    let plan = compute_discord_bitrate_plan(dur, target_mib, 8000)?;
    let limit_bytes = ((max_mb.max(1.0) as f64) * 1024.0 * 1024.0) as u64 - 32_768;

    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip")
        .trim_end_matches("_discord");
    let parent = src.parent().unwrap_or_else(|| Path::new("."));
    let out_path = parent.join(format!("{stem}_discord.mp4"));
    let mut tmp_guard =
        TempFileGuard::new(parent.join(format!(".{stem}_discord_{}.tmp.mp4", next_unique_id())));

    let enc = detect_gpu_encoder_for_preference(&active_encoder_preference());
    encode_under_size_limit(
        &ffmpeg,
        src_path,
        None,
        &enc,
        plan,
        limit_bytes,
        tmp_guard.path(),
    )?;

    fs::rename(tmp_guard.path(), &out_path)
        .map_err(|e| format!("Failed to finalize Discord clip: {e}"))?;
    tmp_guard.disarm();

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
        use std::os::windows::process::CommandExt;
        let sanitized = path.replace('"', "");
        let _ = Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{sanitized}\""))
            .spawn();
    }
    #[cfg(not(windows))]
    let _ = path;
}

pub fn delete_clip_file(path: &str) -> Result<(), String> {
    let p = Path::new(path);
    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
        let thumbs_dir = clips_thumbs_dir();
        let _ = fs::remove_file(thumbs_dir.join(format!("{stem}.png")));
        let hashed_prefix = format!("{stem}_");
        if let Ok(rd) = fs::read_dir(&thumbs_dir) {
            for e in rd.flatten() {
                let tp = e.path();
                if let Some(fname) = tp.file_name().and_then(|n| n.to_str()) {
                    if fname.starts_with(&hashed_prefix) && fname.ends_with(".png") {
                        let _ = fs::remove_file(&tp);
                    }
                }
            }
        }
    }
    evict_cached_duration(path);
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
            return format!("{dur:.1}s · 1080p60 High Quality (GPU)");
        }
        match compute_discord_bitrate_plan(dur, self.target_mib(), 14_000) {
            Ok(plan) => {
                let res = match plan.max_height {
                    Some(360) => "360p",
                    Some(480) => "480p",
                    Some(720) => "720p",
                    _ => "1080p",
                };
                format!(
                    "{dur:.1}s · {res} · ~{:.1} Mbps (< {})",
                    plan.video_kbps as f32 / 1000.0,
                    self.label()
                )
            }
            Err(_) => format!("{dur:.1}s · Too long for {} (trim shorter)", self.label()),
        }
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

fn extract_filmstrip_frames(
    ffmpeg: &Path,
    mp4_path: &str,
    duration_sec: f32,
    keyframes_only: bool,
) -> Vec<RgbFrame> {
    let fps = (FILMSTRIP_COUNT as f32 / duration_sec).clamp(0.05, 30.0);
    let vf = format!(
        "fps={fps:.4},scale={FILMSTRIP_W}:{FILMSTRIP_H}:force_original_aspect_ratio=decrease:flags=fast_bilinear,pad={FILMSTRIP_W}:{FILMSTRIP_H}:(ow-iw)/2:(oh-ih)/2:color=#0E1016"
    );
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-threads", "2"]);
    if keyframes_only {
        cmd.args(["-skip_frame", "nokey"]);
    }
    cmd.args([
        "-i",
        mp4_path,
        "-an",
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
    if let Ok(out) = run_cmd_output_in_job(&mut cmd) {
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
    filmstrip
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
    let duration_sec = probe_duration_opt(p)
        .ok_or_else(|| "Could not determine clip duration (ffprobe/ffmpeg failed).".to_string())?;

    // 1. Fast keyframe-only filmstrip extraction for longer clips (10x-30x faster), with safe fallback
    let mut filmstrip = if duration_sec > 8.0 {
        extract_filmstrip_frames(&ffmpeg, mp4_path, duration_sec, true)
    } else {
        Vec::new()
    };
    if filmstrip.len() < 3 {
        filmstrip = extract_filmstrip_frames(&ffmpeg, mp4_path, duration_sec, false);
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

    let seek = if time_sec.is_finite() {
        time_sec.max(0.0)
    } else {
        0.0
    };
    let vf = format!(
        "scale={PREVIEW_W}:{PREVIEW_H}:force_original_aspect_ratio=decrease:flags=fast_bilinear,pad={PREVIEW_W}:{PREVIEW_H}:(ow-iw)/2:(oh-ih)/2:color=#0D0F14"
    );
    let mut cmd = Command::new(&ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-threads",
        "2",
        "-ss",
        &format!("{seek:.3}"),
        "-i",
        mp4_path,
        "-an",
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

    let out =
        run_cmd_output_in_job(&mut cmd).map_err(|e| format!("Preview frame seek failed: {e}"))?;
    let expected = (PREVIEW_W * PREVIEW_H * 3) as usize;
    if !out.status.success() || out.stdout.len() < expected {
        return Err("Could not decode preview frame.".into());
    }
    Ok(RgbFrame {
        width: PREVIEW_W,
        height: PREVIEW_H,
        time_sec: seek,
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
    child_pid: Arc<AtomicU32>,
    handle: Option<JoinHandle<()>>,
}

impl ClipVideoPlayer {
    pub fn start(mp4_path: String, start_sec: f32, end_sec: f32) -> Self {
        let s0 = if start_sec.is_finite() {
            start_sec.max(0.0)
        } else {
            0.0
        };
        let s1 = if end_sec.is_finite() {
            end_sec.max(s0 + 0.1)
        } else {
            s0 + 0.1
        };
        let slot = Arc::new(Mutex::new(VideoPlaySlot {
            latest_frame: None,
            frame_seq: 0,
            playing: true,
            playhead_sec: s0,
        }));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let child_pid = Arc::new(AtomicU32::new(0));
        let sl = slot.clone();
        let st = stop_flag.clone();
        let pid_arc = child_pid.clone();

        let handle = thread::Builder::new()
            .name("jimpee-clip-video-play".into())
            .spawn(move || run_video_preview_stream(mp4_path, s0, s1, sl, st, pid_arc))
            .ok();

        Self {
            slot,
            stop_flag,
            child_pid,
            handle,
        }
    }

    pub fn poll_frame(&self, last_seq: &mut u64) -> (bool, f32, Option<RgbFrame>) {
        let mut sl = self.slot.lock();
        let frame = if sl.frame_seq != *last_seq {
            *last_seq = sl.frame_seq;
            sl.latest_frame.take()
        } else {
            None
        };
        (sl.playing, sl.playhead_sec, frame)
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        self.slot.lock().playing = false;
        // Terminate FFmpeg BEFORE joining so a blocked `stdout.read_exact()` unblocks immediately
        // instead of freezing the UI thread for 0.5-3+ seconds on pause/seek/close.
        let pid = self.child_pid.swap(0, Ordering::AcqRel);
        terminate_process_by_pid(pid);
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
    child_pid: Arc<AtomicU32>,
) {
    let Some(ffmpeg) = check_studio_tools().ffmpeg_path else {
        slot.lock().playing = false;
        return;
    };
    let dur = (end_sec - start_sec).max(0.1);
    let fps = 30.0_f32;
    let vf = format!(
        "scale={PREVIEW_W}:{PREVIEW_H}:force_original_aspect_ratio=decrease:flags=fast_bilinear,pad={PREVIEW_W}:{PREVIEW_H}:(ow-iw)/2:(oh-ih)/2:color=#0D0F14"
    );

    let mut cmd = Command::new(&ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-threads",
        "2",
        "-filter_threads",
        "1",
        "-ss",
        &format!("{:.3}", start_sec.max(0.0)),
        "-t",
        &format!("{dur:.3}"),
        "-i",
        &mp4_path,
        "-an",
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
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let Ok(mut child) = cmd.spawn() else {
        slot.lock().playing = false;
        return;
    };
    assign_child_to_kill_job(&child);
    child_pid.store(child.id(), Ordering::Release);

    if stop.load(Ordering::Relaxed) {
        let _ = child.kill();
        let _ = child.wait();
        child_pid.store(0, Ordering::Release);
        slot.lock().playing = false;
        return;
    }

    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        child_pid.store(0, Ordering::Release);
        slot.lock().playing = false;
        return;
    };

    let frame_bytes = (PREVIEW_W * PREVIEW_H * 3) as usize;
    let mut buf = vec![0u8; frame_bytes];
    let mut t0: Option<Instant> = None;
    let mut idx = 0u64;

    while !stop.load(Ordering::Relaxed) {
        if stdout.read_exact(&mut buf).is_err() {
            break;
        }
        // Anchor wall-clock pacing to frame 0 arrival (after FFmpeg startup & keyframe seek)
        let origin = *t0.get_or_insert_with(Instant::now);
        let target_elapsed = Duration::from_secs_f32(idx as f32 / fps);
        let now_elapsed = origin.elapsed();

        if target_elapsed > now_elapsed {
            let mut rem = target_elapsed - now_elapsed;
            while rem > Duration::ZERO && !stop.load(Ordering::Relaxed) {
                let step = rem.min(Duration::from_millis(10));
                thread::sleep(step);
                rem = rem.saturating_sub(step);
            }
        } else if now_elapsed > target_elapsed + Duration::from_millis(66) {
            // Drop late frames rather than falling progressively behind audio on heavy clips
            idx += 1;
            continue;
        }

        if stop.load(Ordering::Relaxed) {
            break;
        }

        let playhead = (start_sec + idx as f32 / fps).min(end_sec);
        {
            let mut sl = slot.lock();
            // Reuse unconsumed frame buffer when available so zero extra 691 KB copies occur
            let recycled = sl
                .latest_frame
                .take()
                .map(|f| f.rgb)
                .filter(|v| v.len() == frame_bytes);
            let outgoing =
                std::mem::replace(&mut buf, recycled.unwrap_or_else(|| vec![0u8; frame_bytes]));
            sl.latest_frame = Some(RgbFrame {
                width: PREVIEW_W,
                height: PREVIEW_H,
                time_sec: playhead,
                rgb: outgoing,
            });
            sl.frame_seq = sl.frame_seq.wrapping_add(1);
            sl.playhead_sec = playhead;
        }
        idx += 1;
    }

    child_pid.store(0, Ordering::Release);
    let _ = child.kill();
    let _ = child.wait();
    slot.lock().playing = false;
}

fn run_nitro_original_encode(
    ffmpeg: &Path,
    src_path: &str,
    s0: f32,
    dur: f32,
    enc: &GpuEncoderInfo,
    tmp_out: &Path,
) -> Result<(), String> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-threads",
        "4",
        "-ss",
        &format!("{s0:.3}"),
        "-t",
        &format!("{dur:.3}"),
        "-i",
        src_path,
    ]);
    match enc.codec.as_str() {
        "h264_nvenc" => {
            cmd.args([
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p5",
                "-rc",
                "vbr",
                "-cq",
                "19",
                "-b:v",
                "14M",
                "-maxrate",
                "20M",
                "-bufsize",
                "28M",
                "-pix_fmt",
                "nv12",
            ]);
        }
        "h264_amf" => {
            cmd.args([
                "-c:v",
                "h264_amf",
                "-usage",
                "transcoding",
                "-quality",
                "balanced",
                "-profile",
                "high",
                "-rc",
                "vbr_peak",
                "-b:v",
                "14M",
                "-maxrate",
                "20M",
                "-bufsize",
                "28M",
                "-bf",
                "0",
                "-async_depth",
                "4",
                "-pix_fmt",
                "nv12",
            ]);
        }
        "h264_qsv" => {
            cmd.args([
                "-c:v",
                "h264_qsv",
                "-preset",
                "veryfast",
                "-global_quality",
                "20",
                "-pix_fmt",
                "nv12",
            ]);
        }
        _ => {
            cmd.args([
                "-c:v", "libx264", "-preset", "veryfast", "-crf", "19", "-pix_fmt", "yuv420p",
            ]);
        }
    }
    cmd.args([
        "-c:a",
        "aac",
        "-b:a",
        "192k",
        "-movflags",
        "+faststart",
        &tmp_out.to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = run_cmd_output_in_job(&mut cmd).map_err(|e| format!("Clip export failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "FFmpeg clip export failed.".into()
        } else {
            err
        });
    }
    Ok(())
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

    let total_dur = probe_duration_opt(src)
        .ok_or_else(|| "Could not determine clip duration (ffprobe/ffmpeg failed).".to_string())?;
    let (s0, s1) = clamp_trim_range(start_sec, end_sec, total_dur, 0.2_f32.min(total_dur));
    let dur = (s1 - s0).max(0.1);

    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() % 10_000)
        .unwrap_or(0);
    let parent = src.parent().unwrap_or_else(|| Path::new("."));
    let out_path = unique_clip_path(parent, &format!("{stem}_{}_{stamp}", tier.file_suffix()));
    let mut tmp_guard = TempFileGuard::new(parent.join(format!(
        ".{stem}_{}_{}.tmp.mp4",
        tier.file_suffix(),
        next_unique_id()
    )));

    let enc = detect_gpu_encoder_for_preference(&active_encoder_preference());
    if tier == DiscordTier::NitroOriginal {
        let res = run_nitro_original_encode(&ffmpeg, src_path, s0, dur, &enc, tmp_guard.path());
        if res.is_err() && enc.is_hardware {
            run_nitro_original_encode(
                &ffmpeg,
                src_path,
                s0,
                dur,
                &cpu_fallback_encoder(),
                tmp_guard.path(),
            )?;
        } else {
            res?;
        }
    } else {
        let plan = compute_discord_bitrate_plan(dur, tier.target_mib(), 14_000)?;
        let limit_bytes = ((tier.limit_mb() as f64) * 1024.0 * 1024.0) as u64 - 32_768;
        encode_under_size_limit(
            &ffmpeg,
            src_path,
            Some((s0, dur)),
            &enc,
            plan,
            limit_bytes,
            tmp_guard.path(),
        )?;
    }

    fs::rename(tmp_guard.path(), &out_path)
        .map_err(|e| format!("Failed to finalize Discord clip: {e}"))?;
    tmp_guard.disarm();

    let mut info = inspect_clip_file(&out_path, true);
    info.is_discord_compressed = true;
    Ok(info)
}

#[cfg(test)]
mod recorder_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_local_timestamp_is_fast_and_well_formed() {
        let ts = format_local_timestamp();
        #[cfg(windows)]
        {
            assert_eq!(ts.len(), 15, "Expected YYYYMMDD_HHMMSS, got {ts}");
            assert_eq!(ts.as_bytes()[8], b'_');
            assert!(ts[..8].chars().all(|c| c.is_ascii_digit()));
            assert!(ts[9..].chars().all(|c| c.is_ascii_digit()));
        }
        #[cfg(not(windows))]
        assert!(!ts.is_empty());
    }

    #[test]
    fn parse_ffmpeg_duration_stderr_parses_standard_header() {
        let sample =
            "Input #0, mov,mp4:\n  Duration: 00:01:23.45, start: 0.000000, bitrate: 8000 kb/s\n";
        let dur = parse_ffmpeg_duration_stderr(sample).expect("parsed duration");
        assert!((dur - 83.45).abs() < 0.01);
        assert!(parse_ffmpeg_duration_stderr("Duration: N/A, bitrate: N/A").is_none());
    }

    #[test]
    fn discord_bitrate_plan_respects_budget_on_long_clips() {
        // 30s clip at 10 MB (9.1 MiB target) -> ~2484 total kbps
        let p30 = compute_discord_bitrate_plan(30.0, 9.1, 14_000).expect("30s plan");
        assert!(p30.video_kbps > 2000 && p30.video_kbps < 2600);
        assert_eq!(p30.max_height, None);

        // 240s (4-min) clip at 10 MB -> total budget ~310 kbps, MUST NOT clamp video up to 320 kbps!
        let p240 = compute_discord_bitrate_plan(240.0, 9.1, 14_000).expect("240s plan");
        let total_240 = p240.video_kbps + p240.audio_kbps;
        assert!(
            total_240 <= 315,
            "4-min 10MB budget must not exceed ~310 kbps, got {total_240}"
        );
        assert_eq!(p240.max_height, Some(360));

        // 15-min clip at 10 MB -> mathematically impossible to fit cleanly -> explicit Err
        assert!(compute_discord_bitrate_plan(900.0, 9.1, 14_000).is_err());
    }

    #[test]
    fn discord_clip_name_matches_legacy_and_tier_suffixes() {
        assert!(is_discord_clip_name("JIMPEE_Clip_2026_discord"));
        assert!(is_discord_clip_name("JIMPEE_Clip_2026_discord_10mb_4821"));
        assert!(is_discord_clip_name("JIMPEE_Clip_2026_discord_hq_0012"));
        assert!(!is_discord_clip_name("JIMPEE_Clip_20260101_120000"));
    }

    #[test]
    fn compute_scaled_dimensions_preserves_aspect_and_even_alignment() {
        assert_eq!(
            compute_scaled_dimensions(2560, 1440, 1080),
            Some((1920, 1080))
        );
        assert_eq!(
            compute_scaled_dimensions(2560, 1440, 720),
            Some((1280, 720))
        );
        assert_eq!(
            compute_scaled_dimensions(3840, 2160, 1080),
            Some((1920, 1080))
        );
        assert_eq!(
            compute_scaled_dimensions(3440, 1440, 1080),
            Some((2580, 1080))
        );
        assert_eq!(
            compute_scaled_dimensions(3440, 1440, 720),
            Some((1720, 720))
        );
        // Native / no downscaling needed returns None
        assert_eq!(compute_scaled_dimensions(2560, 1440, 0), None);
        assert_eq!(compute_scaled_dimensions(1920, 1080, 1080), None);
        assert_eq!(compute_scaled_dimensions(1280, 720, 1080), None);
        // Odd width/height inputs always yield even output dimensions
        let (uw, uh) = compute_scaled_dimensions(2561, 1441, 1081).expect("scaled odd");
        assert_eq!(uw % 2, 0);
        assert_eq!(uh % 2, 0);
    }

    #[test]
    fn video_encoder_args_zero_copy_vs_compat_and_amf_flags() {
        let amf = GpuEncoderInfo {
            codec: "h264_amf".into(),
            label: "AMD AMF GPU".into(),
            is_hardware: true,
        };
        let amf_zc = build_video_encoder_args(&amf, 60, "Balanced", false);
        assert!(
            !amf_zc.iter().any(|a| a == "-pix_fmt"),
            "zero-copy must omit -pix_fmt"
        );
        assert!(amf_zc.windows(2).any(|w| w == ["-usage", "transcoding"]));
        assert!(amf_zc.windows(2).any(|w| w == ["-rc", "vbr_peak"]));
        assert!(amf_zc.windows(2).any(|w| w == ["-bf", "0"]));
        assert!(amf_zc.windows(2).any(|w| w == ["-forced_idr", "true"]));
        assert!(amf_zc.windows(2).any(|w| w == ["-header_spacing", "120"]));
        assert!(amf_zc.windows(2).any(|w| w == ["-async_depth", "4"]));
        assert!(amf_zc.windows(2).any(|w| w == ["-frame_skipping", "false"]));

        let amf_compat = build_video_encoder_args(&amf, 60, "Compact", true);
        assert!(amf_compat.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));
        assert!(amf_compat.windows(2).any(|w| w == ["-quality", "speed"]));

        let nvenc = GpuEncoderInfo {
            codec: "h264_nvenc".into(),
            label: "NVIDIA NVENC GPU".into(),
            is_hardware: true,
        };
        let nv_zc = build_video_encoder_args(&nvenc, 60, "Balanced", false);
        assert!(!nv_zc.iter().any(|a| a == "-pix_fmt"));
        assert!(nv_zc.windows(2).any(|w| w == ["-forced-idr", "1"]));
        let nv_compat = build_video_encoder_args(&nvenc, 60, "Balanced", true);
        assert!(nv_compat.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));

        let qsv = GpuEncoderInfo {
            codec: "h264_qsv".into(),
            label: "Intel QuickSync GPU".into(),
            is_hardware: true,
        };
        let qsv_zc = build_video_encoder_args(&qsv, 60, "Balanced", false);
        assert!(!qsv_zc.iter().any(|a| a == "-pix_fmt"));
        let qsv_compat = build_video_encoder_args(&qsv, 60, "Balanced", true);
        assert!(qsv_compat.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));

        let x264 = cpu_fallback_encoder();
        let cpu_args = build_video_encoder_args(&x264, 60, "Balanced", true);
        assert!(cpu_args.windows(2).any(|w| w == ["-pix_fmt", "yuv420p"]));
    }

    #[test]
    fn replay_capture_args_build_expected_zero_copy_and_fallback_pipelines() {
        let amf = GpuEncoderInfo {
            codec: "h264_amf".into(),
            label: "AMD AMF GPU".into(),
            is_hardware: true,
        };
        let (t1, in1, vf1) = build_replay_capture_args(
            &amf,
            CapturePipelineMode::ZeroCopyPrimary,
            60,
            1080,
            &screen(Some(0)),
        );
        assert_eq!(t1, vec!["-threads", "2", "-filter_threads", "1"]);
        assert!(in1.starts_with("ddagrab="));
        assert!(in1.contains("allow_fallback=1"));
        assert_eq!(
            vf1.as_deref(),
            Some("hwmap=derive_device=amf,vpp_amf=w=1920:h=1080:format=nv12:scale_type=bilinear:color_profile=bt709")
        );

        let (_, in2, vf2) = build_replay_capture_args(
            &amf,
            CapturePipelineMode::ZeroCopyAlt,
            60,
            1080,
            &screen(Some(0)),
        );
        assert!(in2.starts_with("gfxcapture="));
        assert!(in2.contains("width=1920:height=1080"));
        assert!(vf2.is_none());

        let nvenc = GpuEncoderInfo {
            codec: "h264_nvenc".into(),
            label: "NVIDIA NVENC GPU".into(),
            is_hardware: true,
        };
        // Native NVENC uses ddagrab directly with no -vf
        let (_, nv_in_nat, nv_vf_nat) = build_replay_capture_args(
            &nvenc,
            CapturePipelineMode::ZeroCopyPrimary,
            60,
            0,
            &screen(Some(0)),
        );
        assert!(nv_in_nat.starts_with("ddagrab="));
        assert!(nv_vf_nat.is_none());

        // Scaled NVENC uses gfxcapture with exact even width/height
        let (_, nv_in_sc, nv_vf_sc) = build_replay_capture_args(
            &nvenc,
            CapturePipelineMode::ZeroCopyPrimary,
            60,
            720,
            &screen(Some(0)),
        );
        assert!(nv_in_sc.starts_with("gfxcapture="));
        assert!(nv_in_sc.contains("width=1280:height=720"));
        assert!(nv_vf_sc.is_none());

        // QSV uses hwmap=derive_device=qsv,scale_qsv=...
        let qsv = GpuEncoderInfo {
            codec: "h264_qsv".into(),
            label: "Intel QuickSync GPU".into(),
            is_hardware: true,
        };
        let (_, qsv_in, qsv_vf) = build_replay_capture_args(
            &qsv,
            CapturePipelineMode::ZeroCopyPrimary,
            60,
            1080,
            &screen(Some(0)),
        );
        assert!(qsv_in.starts_with("ddagrab="));
        assert_eq!(
            qsv_vf.as_deref(),
            Some("hwmap=derive_device=qsv,scale_qsv=w=1920:h=1080:format=nv12")
        );

        // GpuCompat uses fast_bilinear hwdownload fallback
        let (tc, inc, vfc) = build_replay_capture_args(
            &amf,
            CapturePipelineMode::GpuCompat,
            60,
            1080,
            &screen(Some(0)),
        );
        assert_eq!(tc, vec!["-threads", "2", "-filter_threads", "2"]);
        assert!(inc.starts_with("ddagrab="));
        assert!(vfc.as_deref().unwrap().contains("fast_bilinear"));
    }

    /// A 1440p screen, by its number on the main graphics card.
    fn screen(output: Option<u32>) -> Screen {
        Screen {
            monitor: 0x1_0003,
            width: 2560,
            height: 1440,
            output,
        }
    }

    #[test]
    fn every_way_to_capture_films_the_chosen_screen() {
        let encoder = |codec: &str| GpuEncoderInfo {
            codec: codec.into(),
            label: codec.into(),
            is_hardware: true,
        };
        for codec in ["h264_amf", "h264_nvenc", "h264_qsv", "libx264"] {
            for mode in [
                CapturePipelineMode::ZeroCopyPrimary,
                CapturePipelineMode::ZeroCopyAlt,
                CapturePipelineMode::GpuCompat,
                CapturePipelineMode::CpuFallback,
            ] {
                for max_height in [0, 1080] {
                    let source = |output| {
                        let enc = encoder(codec);
                        build_replay_capture_args(&enc, mode, 60, max_height, &screen(output)).1
                    };
                    let second = source(Some(1));
                    assert!(
                        second.starts_with("ddagrab=output_idx=1:")
                            || second.starts_with("gfxcapture=hmonitor=65539:"),
                        "{codec} {mode:?}: {second}"
                    );
                    // Out of reach for ddagrab, which only sees the main graphics card
                    let elsewhere = source(None);
                    assert!(
                        elsewhere.starts_with("gfxcapture=hmonitor=65539:"),
                        "{codec} {mode:?}: {elsewhere}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_way_to_capture_that_never_worked_is_replaced_by_the_next() {
        let mut tries = CaptureTries::new(CapturePipelineMode::ZeroCopyPrimary);
        let mut seen = vec![tries.mode];
        let mut waited = Duration::ZERO;
        while let Some(wait) = tries.ended(false, "h264_nvenc", false) {
            seen.push(tries.mode);
            waited += wait;
        }
        seen.dedup();
        assert_eq!(
            seen,
            [
                CapturePipelineMode::ZeroCopyPrimary,
                CapturePipelineMode::GpuCompat,
                CapturePipelineMode::CpuFallback
            ]
        );
        assert!((20..60).contains(&waited.as_secs()), "{waited:?}");
    }

    #[test]
    fn a_way_to_capture_that_worked_is_kept_until_the_screen_is_back() {
        // A game changing the display mode, a Windows permission prompt, a locked screen
        for mode in [
            CapturePipelineMode::ZeroCopyPrimary,
            CapturePipelineMode::GpuCompat,
        ] {
            let mut tries = CaptureTries::new(mode);
            assert_eq!(
                tries.ended(true, "h264_nvenc", false),
                Some(Duration::from_millis(500))
            );
            for _ in 0..200 {
                let wait = tries
                    .ended(false, "h264_nvenc", false)
                    .expect("kept trying");
                assert!(wait <= Duration::from_secs(8));
                assert_eq!(tries.mode, mode);
            }
        }
    }

    #[test]
    fn capture_pipeline_fallback_order_steps_down_gracefully() {
        assert_eq!(
            CapturePipelineMode::ZeroCopyPrimary.next_fallback("h264_amf", true),
            Some(CapturePipelineMode::ZeroCopyAlt)
        );
        assert_eq!(
            CapturePipelineMode::ZeroCopyAlt.next_fallback("h264_amf", true),
            Some(CapturePipelineMode::GpuCompat)
        );
        assert_eq!(
            CapturePipelineMode::GpuCompat.next_fallback("h264_amf", true),
            Some(CapturePipelineMode::CpuFallback)
        );
        assert_eq!(
            CapturePipelineMode::CpuFallback.next_fallback("h264_amf", true),
            None
        );

        assert_eq!(
            CapturePipelineMode::ZeroCopyPrimary.next_fallback("h264_nvenc", true),
            Some(CapturePipelineMode::GpuCompat)
        );
        assert_eq!(
            CapturePipelineMode::GpuCompat.next_fallback("h264_nvenc", true),
            Some(CapturePipelineMode::CpuFallback)
        );

        assert_eq!(
            CapturePipelineMode::ZeroCopyPrimary.next_fallback("h264_qsv", true),
            Some(CapturePipelineMode::ZeroCopyAlt)
        );
        assert_eq!(
            CapturePipelineMode::ZeroCopyPrimary.next_fallback("h264_qsv", false),
            Some(CapturePipelineMode::GpuCompat)
        );
        assert_eq!(
            CapturePipelineMode::CpuFallback.next_fallback("libx264", false),
            None
        );
    }

    #[test]
    fn discord_nitro_estimate_is_vendor_neutral() {
        let s = DiscordTier::NitroOriginal.estimate_summary(15.0);
        assert!(
            s.contains("(GPU)"),
            "expected vendor-neutral (GPU), got {s}"
        );
        assert!(!s.contains("NVENC"), "must not hardcode NVENC, got {s}");
    }

    #[test]
    fn bulk_audio_mix_matches_sample_scaling_and_clamping() {
        let mut desk_q: VecDeque<f32> = VecDeque::from(vec![0.5, -0.5, 0.9, -0.9]);
        let mut mic_q: VecDeque<f32> = VecDeque::from(vec![0.25, 0.25]);
        let mut desk_buf = [0.0_f32; 4];
        let mut mic_buf = [0.0_f32; 4];
        let mut out = [0u8; 8];
        mix_block_to_s16le(
            &mut desk_q,
            &mut mic_q,
            &mut desk_buf,
            &mut mic_buf,
            true,
            true,
            1.0,
            1.0,
            &mut out,
        );
        assert!(desk_q.is_empty());
        assert!(mic_q.is_empty());
        let s0 = i16::from_le_bytes([out[0], out[1]]);
        let s1 = i16::from_le_bytes([out[2], out[3]]);
        let s2 = i16::from_le_bytes([out[4], out[5]]);
        let s3 = i16::from_le_bytes([out[6], out[7]]);
        assert!((s0 - (0.75 * 32767.0) as i16).abs() <= 1);
        assert!((s1 - (-0.25 * 32767.0) as i16).abs() <= 1);
        assert!((s2 - (0.9 * 32767.0) as i16).abs() <= 1);
        assert!((s3 - (-0.9 * 32767.0) as i16).abs() <= 1);

        // Short/mismatched buffers & odd output byte slice must never panic
        let mut dq2: VecDeque<f32> = VecDeque::from(vec![0.5, 0.5, 0.5, 0.5]);
        let mut mq2: VecDeque<f32> = VecDeque::from(vec![0.25, 0.25, 0.25]);
        let mut db2 = [0.0_f32; 4];
        let mut mb2 = [0.0_f32; 2];
        let mut odd_out = [0xAAu8; 3]; // only room for 1 complete i16 sample (3 / 2 == 1)
        mix_block_to_s16le(
            &mut dq2,
            &mut mq2,
            &mut db2,
            &mut mb2,
            true,
            true,
            1.0,
            1.0,
            &mut odd_out,
        );
        let only = i16::from_le_bytes([odd_out[0], odd_out[1]]);
        assert!((only - (0.75 * 32767.0) as i16).abs() <= 1);
        assert_eq!(odd_out[2], 0xAA, "trailing odd byte must remain untouched");
        assert_eq!(dq2.len(), 3);
        assert_eq!(mq2.len(), 2);
    }

    #[test]
    fn hevc_and_av1_encoder_args_match_verified_flags_and_omit_forbidden_flags() {
        // hevc_amf: NO -bf, NO -header_spacing, NO -frame_skipping; zero-copy omits -pix_fmt
        let hevc_amf = GpuEncoderInfo {
            codec: "hevc_amf".into(),
            label: "AMD AMF HEVC".into(),
            is_hardware: true,
        };
        let args_zc = build_video_encoder_args(&hevc_amf, 60, "Balanced", false);
        assert!(!args_zc.iter().any(|a| a == "-pix_fmt"));
        assert!(!args_zc.iter().any(|a| a == "-bf"));
        assert!(!args_zc.iter().any(|a| a == "-header_spacing"));
        assert!(!args_zc.iter().any(|a| a == "-frame_skipping"));
        assert!(args_zc.windows(2).any(|w| w == ["-c:v", "hevc_amf"]));
        assert!(args_zc.windows(2).any(|w| w == ["-usage", "transcoding"]));
        assert!(args_zc.windows(2).any(|w| w == ["-quality", "balanced"]));
        assert!(args_zc.windows(2).any(|w| w == ["-profile", "main"]));
        assert!(args_zc.windows(2).any(|w| w == ["-rc", "vbr_peak"]));
        assert!(args_zc
            .windows(2)
            .any(|w| w == ["-header_insertion_mode", "gop"]));
        assert!(args_zc.windows(2).any(|w| w == ["-gops_per_idr", "1"]));
        assert!(args_zc.windows(2).any(|w| w == ["-forced_idr", "true"]));
        assert!(args_zc.windows(2).any(|w| w == ["-async_depth", "4"]));
        assert!(args_zc.windows(2).any(|w| w == ["-skip_frame", "false"]));
        let args_compat = build_video_encoder_args(&hevc_amf, 60, "Compact", true);
        assert!(args_compat.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));
        assert!(args_compat.windows(2).any(|w| w == ["-quality", "speed"]));

        // av1_amf: NO -header_spacing, NO -frame_skipping; HAS -bf 0
        let av1_amf = GpuEncoderInfo {
            codec: "av1_amf".into(),
            label: "AMD AMF AV1".into(),
            is_hardware: true,
        };
        let a1_zc = build_video_encoder_args(&av1_amf, 60, "High", false);
        assert!(!a1_zc.iter().any(|a| a == "-pix_fmt"));
        assert!(!a1_zc.iter().any(|a| a == "-header_spacing"));
        assert!(!a1_zc.iter().any(|a| a == "-frame_skipping"));
        assert!(a1_zc.windows(2).any(|w| w == ["-c:v", "av1_amf"]));
        assert!(a1_zc.windows(2).any(|w| w == ["-profile", "main"]));
        assert!(a1_zc
            .windows(2)
            .any(|w| w == ["-header_insertion_mode", "gop"]));
        assert!(a1_zc.windows(2).any(|w| w == ["-bf", "0"]));
        assert!(a1_zc.windows(2).any(|w| w == ["-skip_frame", "false"]));
        let a1_compat = build_video_encoder_args(&av1_amf, 60, "High", true);
        assert!(a1_compat.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));

        // hevc_nvenc: HAS -profile main, -forced-idr 1
        let hevc_nv = GpuEncoderInfo {
            codec: "hevc_nvenc".into(),
            label: "NVIDIA NVENC HEVC".into(),
            is_hardware: true,
        };
        let hnv_zc = build_video_encoder_args(&hevc_nv, 60, "Balanced", false);
        assert!(!hnv_zc.iter().any(|a| a == "-pix_fmt"));
        assert!(hnv_zc.windows(2).any(|w| w == ["-profile", "main"]));
        assert!(hnv_zc.windows(2).any(|w| w == ["-tune", "ll"]));
        assert!(hnv_zc.windows(2).any(|w| w == ["-forced-idr", "1"]));
        let hnv_compat = build_video_encoder_args(&hevc_nv, 60, "Balanced", true);
        assert!(hnv_compat.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));

        // av1_nvenc: NO -profile; CQ mapped to 0..=63
        let av1_nv = GpuEncoderInfo {
            codec: "av1_nvenc".into(),
            label: "NVIDIA NVENC AV1".into(),
            is_hardware: true,
        };
        let anv_zc = build_video_encoder_args(&av1_nv, 60, "Balanced", false);
        assert!(!anv_zc.iter().any(|a| a == "-pix_fmt"));
        assert!(!anv_zc.iter().any(|a| a == "-profile"));
        assert!(anv_zc.windows(2).any(|w| w == ["-forced-idr", "1"]));
        let cq_pos = anv_zc.iter().position(|a| a == "-cq").expect("-cq present");
        let cq_val: u32 = anv_zc[cq_pos + 1].parse().expect("numeric cq");
        assert!(
            (24..=63).contains(&cq_val),
            "av1_nvenc CQ should map 23 -> ~28 in 0..=63, got {cq_val}"
        );
        let anv_compat = build_video_encoder_args(&av1_nv, 60, "Balanced", true);
        assert!(anv_compat.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));

        // hevc_qsv & av1_qsv: -profile main, -forced_idr 1, -async_depth 4
        for codec in ["hevc_qsv", "av1_qsv"] {
            let qsv = GpuEncoderInfo {
                codec: codec.into(),
                label: "Intel QSV".into(),
                is_hardware: true,
            };
            let q_zc = build_video_encoder_args(&qsv, 60, "Balanced", false);
            assert!(!q_zc.iter().any(|a| a == "-pix_fmt"));
            assert!(q_zc.windows(2).any(|w| w == ["-profile", "main"]));
            assert!(q_zc.windows(2).any(|w| w == ["-forced_idr", "1"]));
            assert!(q_zc.windows(2).any(|w| w == ["-async_depth", "4"]));
            let q_compat = build_video_encoder_args(&qsv, 60, "Balanced", true);
            assert!(q_compat.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));
        }
    }

    #[test]
    fn replay_ffmpeg_args_combine_3track_filter_complex_and_send_one_format() {
        let mut cfg = ClipsConfig {
            separate_audio_tracks: true,
            capture_desktop_audio: true,
            capture_mic_audio: true,
            fps: 60,
            max_height: 1080,
            ..Default::default()
        };

        let screen_args = |enc: &GpuEncoderInfo, cfg: &ClipsConfig| {
            let mode = CapturePipelineMode::ZeroCopyPrimary;
            let capture =
                build_replay_capture_args(enc, mode, cfg.fps, cfg.max_height, &screen(Some(0)));
            build_replay_ffmpeg_args(enc, mode, cfg, capture)
        };
        let one_stream = |args: &[String]| {
            let end = [
                "-f",
                "mp4",
                "-movflags",
                "+frag_keyframe+empty_moov+default_base_moof",
                "-frag_duration",
                "200000",
                "-flush_packets",
                "1",
                "pipe:1",
            ];
            args.ends_with(&end.map(String::from)) && !args.iter().any(|a| a.contains("hls"))
        };

        // 1. AV1 AMF ZeroCopyPrimary (HAS video filter + 3-track audio)
        let av1_amf = GpuEncoderInfo {
            codec: "av1_amf".into(),
            label: "AMD AMF AV1".into(),
            is_hardware: true,
        };
        let args = screen_args(&av1_amf, &cfg);
        assert!(
            !args.iter().any(|a| a == "-vf"),
            "MUST NEVER emit -vf alongside -filter_complex"
        );
        assert!(args.windows(2).any(|w| w == ["-ac", "4"]));
        let fc_idx = args
            .iter()
            .position(|a| a == "-filter_complex")
            .expect("-filter_complex present");
        let fc = &args[fc_idx + 1];
        assert!(fc.starts_with("[0:v]hwmap=derive_device=amf,vpp_amf="));
        assert!(fc.contains("[vout];[1:a]asplit=3"));
        assert!(args.windows(2).any(|w| w == ["-map", "[vout]"]));
        assert!(args.windows(2).any(|w| w == ["-map", "[a_mix]"]));
        assert!(args.windows(2).any(|w| w == ["-map", "[a_game]"]));
        assert!(args.windows(2).any(|w| w == ["-map", "[a_mic]"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-metadata:s:a:0", "title=Mix"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-metadata:s:a:1", "title=Game"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-metadata:s:a:2", "title=Mic"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-disposition:a:0", "default"]));
        assert!(args.windows(2).any(|w| w == ["-b:a:0", "192k"]));
        assert!(args.windows(2).any(|w| w == ["-b:a:1", "160k"]));
        assert!(args.windows(2).any(|w| w == ["-b:a:2", "128k"]));
        assert!(one_stream(&args));

        // 2. AV1 NVENC ZeroCopyPrimary (NO video filter + 3-track audio)
        let av1_nv = GpuEncoderInfo {
            codec: "av1_nvenc".into(),
            label: "NVIDIA NVENC AV1".into(),
            is_hardware: true,
        };
        let args_nv = screen_args(&av1_nv, &cfg);
        assert!(!args_nv.iter().any(|a| a == "-vf"));
        assert!(args_nv.windows(2).any(|w| w == ["-map", "0:v"]));
        assert!(args_nv.windows(2).any(|w| w == ["-map", "[a_mix]"]));
        assert!(args_nv.windows(2).any(|w| w == ["-map", "[a_game]"]));
        assert!(args_nv.windows(2).any(|w| w == ["-map", "[a_mic]"]));
        assert!(one_stream(&args_nv));

        // 3. HEVC NVENC with separate_audio_tracks = false -> 2-ch stereo
        cfg.separate_audio_tracks = false;
        let hevc_nv = GpuEncoderInfo {
            codec: "hevc_nvenc".into(),
            label: "NVIDIA NVENC HEVC".into(),
            is_hardware: true,
        };
        let args_2ch = screen_args(&hevc_nv, &cfg);
        assert!(args_2ch.windows(2).any(|w| w == ["-ac", "2"]));
        assert!(!args_2ch.iter().any(|a| a == "-filter_complex"));
        assert!(args_2ch.windows(2).any(|w| w == ["-map", "0:v"]));
        assert!(args_2ch.windows(2).any(|w| w == ["-map", "1:a"]));
        assert!(one_stream(&args_2ch));

        // 4. Saving reads the held stream and copies every track
        let save = build_save_replay_ffmpeg_args(true, Path::new("out.mp4"));
        assert!(save.windows(4).any(|w| w == ["-f", "mp4", "-i", "pipe:0"]));
        assert!(save.windows(2).any(|w| w == ["-map", "0"]));
        assert!(save.windows(2).any(|w| w == ["-c", "copy"]));
        assert!(save
            .windows(2)
            .any(|w| w == ["-metadata:s:a:1", "title=Game"]));
        assert_eq!(save.last().map(String::as_str), Some("out.mp4"));
        let save_single = build_save_replay_ffmpeg_args(false, Path::new("out.mp4"));
        assert!(!save_single.iter().any(|a| a.starts_with("-metadata")));
    }

    #[test]
    fn replay_estimate_matches_what_the_design_promises() {
        let estimate = |quality: &str, buffer_seconds| {
            let e = replay_estimate(&ClipsConfig {
                quality: quality.into(),
                buffer_seconds,
                ..Default::default()
            });
            (e.memory_mb, (e.disk_gb_per_hour * 10.0).round() / 10.0)
        };
        assert_eq!(estimate("Balanced", 60), (109, 4.7));
        assert_eq!(estimate("Compact", 60), (71, 2.9));
        assert_eq!(estimate("High", 120), (337, 7.4));

        // The cap leaves room for a clip that begins up to 2 s early, not much more
        let cfg = ClipsConfig::default();
        let cap_mb = replay_max_bytes(&cfg) as f32 / 1e6;
        assert!((112.0..=125.0).contains(&cap_mb), "{cap_mb} MB");
    }

    #[test]
    fn mix_4ch_block_isolates_desktop_and_mic_channels_and_stays_bounds_safe() {
        // 2 stereo frames: frame 0 has desk=(0.5, -0.25), mic=(0.75, -0.5); frame 1 clips >1.0
        let mut desk_q: VecDeque<f32> = VecDeque::from(vec![0.5, -0.25, 2.0, -2.0]);
        let mut mic_q: VecDeque<f32> = VecDeque::from(vec![0.75, -0.5, -0.1, 0.1]);
        let mut desk_buf = [0.0_f32; 4];
        let mut mic_buf = [0.0_f32; 4];
        let mut out = [0u8; 16]; // 2 frames * 4 ch * 2 bytes

        mix_4ch_block_to_s16le(
            &mut desk_q,
            &mut mic_q,
            &mut desk_buf,
            &mut mic_buf,
            true,
            true,
            1.0,
            1.0,
            &mut out,
        );
        assert!(desk_q.is_empty());
        assert!(mic_q.is_empty());

        let sample = |idx: usize| i16::from_le_bytes([out[idx * 2], out[idx * 2 + 1]]);
        // Frame 0: [desk_L, desk_R, mic_L, mic_R]
        assert!((sample(0) - (0.5 * 32767.0) as i16).abs() <= 1);
        assert!((sample(1) - (-0.25 * 32767.0) as i16).abs() <= 1);
        assert!((sample(2) - (0.75 * 32767.0) as i16).abs() <= 1);
        assert!((sample(3) - (-0.5 * 32767.0) as i16).abs() <= 1);
        // Frame 1: desktop clamped cleanly to [-1, 1], mic untouched
        assert_eq!(sample(4), 32767);
        assert_eq!(sample(5), -32767);
        assert!((sample(6) - (-0.1 * 32767.0) as i16).abs() <= 1);
        assert!((sample(7) - (0.1 * 32767.0) as i16).abs() <= 1);

        // Bounds safety: short output slice (11 bytes -> only 1 complete 8-byte frame)
        let mut dq2: VecDeque<f32> = VecDeque::from(vec![0.25, 0.25, 0.5, 0.5]);
        let mut mq2: VecDeque<f32> = VecDeque::from(vec![0.5, 0.5, 0.25, 0.25]);
        let mut db2 = [0.0_f32; 4];
        let mut mb2 = [0.0_f32; 4];
        let mut short_out = [0xCCu8; 11];
        mix_4ch_block_to_s16le(
            &mut dq2,
            &mut mq2,
            &mut db2,
            &mut mb2,
            true,
            true,
            1.0,
            1.0,
            &mut short_out,
        );
        assert_eq!(&short_out[8..], &[0xCC, 0xCC, 0xCC]);
        assert_eq!(dq2.len(), 2);
        assert_eq!(mq2.len(), 2);
    }

    #[test]
    fn encoder_candidate_fallback_ordering_respects_codec_and_adapter() {
        let amd_av1: Vec<&str> = build_encoder_candidates("av1", "auto", "AMD Radeon RX 7900 XTX")
            .into_iter()
            .map(|(c, _, _)| c)
            .collect();
        assert_eq!(
            &amd_av1[..3],
            &["av1_amf", "hevc_amf", "h264_amf"],
            "AMD auto AV1 must fall back av1_amf -> hevc_amf -> h264_amf first"
        );
        assert_eq!(&amd_av1[3..6], &["av1_nvenc", "hevc_nvenc", "h264_nvenc"]);
        assert_eq!(&amd_av1[6..9], &["av1_qsv", "hevc_qsv", "h264_qsv"]);

        let nv_hevc: Vec<&str> =
            build_encoder_candidates("hevc", "nvenc", "NVIDIA GeForce RTX 4080")
                .into_iter()
                .map(|(c, _, _)| c)
                .collect();
        assert_eq!(nv_hevc, vec!["hevc_nvenc", "h264_nvenc"]);

        let qsv_h264: Vec<&str> = build_encoder_candidates("h264", "qsv", "Intel Arc A770")
            .into_iter()
            .map(|(c, _, _)| c)
            .collect();
        assert_eq!(qsv_h264, vec!["h264_qsv"]);

        assert!(build_encoder_candidates("av1", "cpu", "NVIDIA RTX 4090").is_empty());

        // CapturePipelineMode step-down works for HEVC & AV1 codecs too
        assert_eq!(
            CapturePipelineMode::ZeroCopyPrimary.next_fallback("av1_amf", true),
            Some(CapturePipelineMode::ZeroCopyAlt)
        );
        assert_eq!(
            CapturePipelineMode::ZeroCopyPrimary.next_fallback("hevc_nvenc", false),
            Some(CapturePipelineMode::GpuCompat)
        );
        assert_eq!(
            CapturePipelineMode::ZeroCopyPrimary.next_fallback("av1_qsv", true),
            Some(CapturePipelineMode::ZeroCopyAlt)
        );
    }

    #[test]
    fn infer_game_name_from_filename_handles_both_timestamp_formats_and_excludes_default() {
        assert_eq!(
            infer_game_name_from_filename("Valorant_2026-12-26_18-55-12"),
            "Valorant"
        );
        assert_eq!(
            infer_game_name_from_filename("Valorant_20261226_185512"),
            "Valorant"
        );
        assert_eq!(
            infer_game_name_from_filename("Counter_Strike_2_20261226_185512_discord_10mb_4821"),
            "Counter Strike 2"
        );
        assert_eq!(
            infer_game_name_from_filename("JIMPEE_Clip_20261226_185512"),
            ""
        );
        assert_eq!(
            infer_game_name_from_filename("JIMPEE_Clip_2026-12-26_18-55-12_discord"),
            ""
        );
        assert_eq!(infer_game_name_from_filename("UntimedVideo"), "");
    }

    #[test]
    fn resolve_saved_bookmarks_converts_instants_to_clamped_clip_relative_times() {
        let now = Instant::now();
        let raw = vec![
            (now - Duration::from_secs(45), "Too old".to_string()),
            (now - Duration::from_secs(10), "Clutch".to_string()),
            (now - Duration::from_secs(25), "Opening kill".to_string()),
        ];
        let resolved = resolve_saved_bookmarks(&raw, now, 30.0);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].label, "Opening kill");
        assert!((resolved[0].time_sec - 5.0).abs() < 0.05);
        assert_eq!(resolved[1].label, "Clutch");
        assert!((resolved[1].time_sec - 20.0).abs() < 0.05);
    }

    #[test]
    fn clips_runtime_state_defaults_cleanly_and_probe_gen_increments_on_redetect() {
        let def = ClipsRuntimeState::default();
        assert!(!def.running);
        assert_eq!(def.probe_gen, 0);
        assert!(def.encoder_label.is_empty());
        assert!(def.last_error.is_empty());

        let cfg = ClipsConfig {
            enabled: false,
            encoder_preference: "cpu".into(),
            ..Default::default()
        };
        let rec = ClipRecorder::new(&cfg, None, None);

        // Wait for startup probe to finish (completes in < 50ms for cpu preference)
        let start = Instant::now();
        let mut init_gen = 0;
        while start.elapsed() < Duration::from_secs(3) {
            let rt = rec.runtime_state();
            if rt.probe_gen >= 1 && rt.encoder_label != "Detecting GPU..." {
                init_gen = rt.probe_gen;
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            init_gen >= 1,
            "startup probe should increment probe_gen (got {init_gen})"
        );

        // Trigger explicit GPU re-detect and confirm probe_gen strictly advances
        rec.redetect_gpu();
        let start2 = Instant::now();
        let mut after_gen = init_gen;
        let mut after_label = String::new();
        while start2.elapsed() < Duration::from_secs(3) {
            let rt = rec.runtime_state();
            if rt.probe_gen > init_gen && rt.encoder_label != "Detecting GPU..." {
                after_gen = rt.probe_gen;
                after_label = rt.encoder_label;
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            after_gen > init_gen,
            "redetect_gpu should increment probe_gen past {init_gen} (got {after_gen})"
        );
        assert!(!after_label.is_empty() && after_label != "Detecting GPU...");
    }
}
