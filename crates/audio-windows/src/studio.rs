use crate::com::ComGuard;
use crate::soundboard::decode_audio_to_48k_mono;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TARGET_SR: u32 = 48_000;
const BLOCK_FRAMES: usize = 480;
const WAVEFORM_BINS: usize = 512;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
const STUDIO_CACHE_MAX_AGE_SECS: u64 = 24 * 3600;
const STUDIO_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024;
const STDERR_CAPTURE_LIMIT: usize = 64 * 1024;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static UNIQUE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Generates a process- and thread-unique ID (`{epoch_ms}_{pid}_{seq}`) for temp files.
pub(crate) fn next_unique_id() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{ms}_{}_{seq}", std::process::id())
}

/// RAII guard that removes a temporary file unless disarmed (e.g. after atomic rename).
pub(crate) struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub(crate) fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or_else(|| Path::new(""))
    }

    pub(crate) fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = fs::remove_file(p);
        }
    }
}

/// RAII guard for STA COM initialization (`COINIT_APARTMENTTHREADED`), required by
/// Explorer-style `GetOpenFileNameW` dialogs on worker threads.
pub(crate) struct StaComGuard {
    initialized: bool,
}

impl StaComGuard {
    pub(crate) fn init_sta() -> Self {
        #[cfg(windows)]
        unsafe {
            use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
            let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            Self {
                initialized: hr.is_ok(),
            }
        }
        #[cfg(not(windows))]
        {
            Self { initialized: false }
        }
    }
}

impl Drop for StaComGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.initialized {
            unsafe {
                use windows::Win32::System::Com::CoUninitialize;
                CoUninitialize();
            }
        }
    }
}

// ============================================================================
// Process-Global Win32 Kill-On-Close Job Object (Zero Orphaned ffmpeg/yt-dlp)
// ============================================================================

#[cfg(windows)]
mod win_job {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *const c_void, lp_name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    static KILL_JOB: OnceLock<usize> = OnceLock::new();

    pub(super) fn get_or_create_job() -> *mut c_void {
        *KILL_JOB.get_or_init(|| unsafe {
            let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if h.is_null() {
                return 0;
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                h,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                let _ = CloseHandle(h);
                return 0;
            }
            h as usize
        }) as *mut c_void
    }

    pub(super) fn assign_child(child: &Child) {
        let job = get_or_create_job();
        if !job.is_null() {
            unsafe {
                let _ = AssignProcessToJobObject(job, child.as_raw_handle());
            }
        }
    }

    pub(super) fn terminate_pid(pid: u32) {
        if pid == 0 {
            return;
        }
        use windows::Win32::Foundation::CloseHandle as WinCloseHandle;
        use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                let _ = TerminateProcess(h, 1);
                let _ = WinCloseHandle(h);
            }
        }
    }
}

/// Attaches a spawned subprocess to JIMPEE's kill-on-close Win32 Job Object so app exit/crash
/// can never leave orphaned `ffmpeg.exe` or `yt-dlp.exe` processes behind.
pub(crate) fn assign_child_to_kill_job(child: &Child) {
    #[cfg(windows)]
    win_job::assign_child(child);
    #[cfg(not(windows))]
    let _ = child;
}

/// Immediately terminates a child process by PID (used to unblock `read_exact`/`write_all` on stop).
pub(crate) fn terminate_process_by_pid(pid: u32) {
    #[cfg(windows)]
    win_job::terminate_pid(pid);
    #[cfg(not(windows))]
    let _ = pid;
}

/// Spawns `cmd` with null stdin, piped stdout/stderr, attaches it to the kill-on-close Job Object,
/// and drains stdout/stderr concurrently via `wait_with_output`.
pub(crate) fn run_cmd_output_in_job(cmd: &mut Command) -> std::io::Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = cmd.spawn()?;
    assign_child_to_kill_job(&child);
    child.wait_with_output()
}

/// Like [`run_cmd_output_in_job`], while `feed` writes the program's input.
pub(crate) fn run_cmd_output_in_job_with_input(
    cmd: &mut Command,
    feed: impl FnOnce(&mut dyn Write) -> std::io::Result<()> + Send,
) -> std::io::Result<Output> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    assign_child_to_kill_job(&child);
    let input = child.stdin.take();
    std::thread::scope(|scope| {
        let feeder = scope.spawn(move || match input {
            Some(mut input) => feed(&mut input),
            None => Ok(()),
        });
        let output = child.wait_with_output()?;
        match feeder.join() {
            // It stopped reading: its own output says why
            Ok(Err(e)) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e),
            _ => Ok(output),
        }
    })
}

#[derive(Debug, Clone, Default)]
pub struct StudioToolsStatus {
    pub yt_dlp_path: Option<PathBuf>,
    pub ffmpeg_path: Option<PathBuf>,
}

impl StudioToolsStatus {
    pub fn ready(&self) -> bool {
        self.yt_dlp_path.is_some() && self.ffmpeg_path.is_some()
    }
}

#[derive(Debug, Clone)]
pub struct StudioEditParams {
    pub start_sec: f32,
    pub end_sec: f32,
    pub fade_in_ms: f32,
    pub fade_out_ms: f32,
    pub gain_db: f32,
    pub normalize: bool,
    pub speed: f32,
    pub loop_preview: bool,
}

impl Default for StudioEditParams {
    fn default() -> Self {
        Self {
            start_sec: 0.0,
            end_sec: 10.0,
            fade_in_ms: 15.0,
            fade_out_ms: 60.0,
            gain_db: 0.0,
            normalize: true,
            speed: 1.0,
            loop_preview: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoadedStudioMedia {
    pub title: String,
    pub source_path: String,
    pub has_video: bool,
    pub duration_sec: f32,
    pub samples_48k: Arc<Vec<f32>>,
    pub waveform_peaks: Vec<f32>,
}

#[derive(Debug, Clone, Default)]
pub struct StudioPreviewState {
    pub is_playing: bool,
    pub playhead_sec: f32,
}

pub fn studio_tools_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("JIMPEE").join("tools")
}

pub fn studio_cache_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("JIMPEE").join("studio_cache");
    let _ = fs::create_dir_all(&dir);
    dir
}

/// Removes stale files (>24 h) and enforces a 512 MB cap on `%LOCALAPPDATA%\JIMPEE\studio_cache\`.
fn prune_studio_cache(keep_path: Option<&Path>) {
    let dir = studio_cache_dir();
    let now = SystemTime::now();
    let mut entries: Vec<(u64, u64, PathBuf)> = Vec::new();
    let mut total_bytes = 0u64;

    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            if keep_path.is_some_and(|kp| kp == p) {
                continue;
            }
            let Ok(meta) = fs::metadata(&p) else {
                continue;
            };
            let len = meta.len();
            let age_secs = meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);

            // Never delete very fresh temp files (<10 min) that another thread may be using
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let is_active_tmp = age_secs < 600
                && (name.starts_with("extract_")
                    || name.starts_with("exp_")
                    || name.starts_with("vid_aud_")
                    || name.contains(".tmp"));
            if is_active_tmp {
                continue;
            }

            if age_secs > STUDIO_CACHE_MAX_AGE_SECS {
                let _ = fs::remove_file(&p);
            } else {
                total_bytes = total_bytes.saturating_add(len);
                entries.push((age_secs, len, p));
            }
        }
    }

    if total_bytes > STUDIO_CACHE_MAX_BYTES {
        // Delete oldest first until under budget
        entries.sort_by_key(|(age, _, _)| std::cmp::Reverse(*age));
        for (_, len, p) in entries {
            if total_bytes <= STUDIO_CACHE_MAX_BYTES {
                break;
            }
            if fs::remove_file(&p).is_ok() {
                total_bytes = total_bytes.saturating_sub(len);
            }
        }
    }
}

pub fn soundboard_clips_dir() -> PathBuf {
    if let Ok(cfg_dir) = audio_core::config_dir() {
        let dir = cfg_dir.join("soundboard_clips");
        let _ = fs::create_dir_all(&dir);
        return dir;
    }
    let dir = studio_cache_dir().join("soundboard_clips");
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn exported_media_dir(video: bool) -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let folder = if video { "Videos" } else { "Music" };
    let dir = home.join(folder).join("JIMPEE Clips");
    let _ = fs::create_dir_all(&dir);
    dir
}

fn find_tool(exe_name: &str) -> Option<PathBuf> {
    let local = studio_tools_dir().join(exe_name);
    if local.exists() {
        return Some(local);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join("tools").join(exe_name);
            if beside.exists() {
                return Some(beside);
            }
        }
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        for p in std::env::split_paths(&path_env) {
            let cand = p.join(exe_name);
            if cand.exists() {
                return Some(cand);
            }
        }
    }
    None
}

pub fn check_studio_tools() -> StudioToolsStatus {
    StudioToolsStatus {
        yt_dlp_path: find_tool("yt-dlp.exe"),
        ffmpeg_path: find_tool("ffmpeg.exe"),
    }
}

/// Locates `ffprobe.exe` beside the active `ffmpeg.exe`, in JIMPEE tools, or on `PATH`.
pub(crate) fn find_ffprobe_path() -> Option<PathBuf> {
    if let Some(ffmpeg) = check_studio_tools().ffmpeg_path {
        if let Some(beside) = ffmpeg
            .parent()
            .map(|d| d.join("ffprobe.exe"))
            .filter(|p| p.exists())
        {
            return Some(beside);
        }
    }
    find_tool("ffprobe.exe")
}

/// Downloads portable `yt-dlp.exe`, `ffmpeg.exe`, and `ffprobe.exe` into `%LOCALAPPDATA%\JIMPEE\tools\`
/// using atomic `.tmp` staging and `--version` smoke verification (no admin needed).
pub fn install_studio_tools<F>(mut on_status: F) -> Result<StudioToolsStatus, String>
where
    F: FnMut(String),
{
    let tools_dir = studio_tools_dir();
    fs::create_dir_all(&tools_dir).map_err(|e| format!("Failed to create tools dir: {e}"))?;

    let status = check_studio_tools();
    if status.ready() && find_ffprobe_path().is_some() {
        crate::clips::invalidate_gpu_encoder_cache();
        return Ok(status);
    }

    on_status("Downloading portable yt-dlp & FFmpeg (no admin needed)...".into());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let uid = next_unique_id();
        let ps_script = format!(
            r#"$ErrorActionPreference='Stop'; $ProgressPreference='SilentlyContinue';
$d = '{dir}'; New-Item -ItemType Directory -Force -Path $d | Out-Null;
$yt = Join-Path $d 'yt-dlp.exe';
if (-not (Test-Path $yt)) {{
  $ytTmp = Join-Path $d 'yt-dlp.exe.tmp.{uid}';
  try {{
    & curl.exe -sSL --fail 'https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe' -o $ytTmp;
    if ($LASTEXITCODE -ne 0) {{ throw 'yt-dlp download failed' }}
    & $ytTmp --version | Out-Null;
    if ($LASTEXITCODE -ne 0) {{ throw 'yt-dlp verification failed' }}
    Move-Item -Path $ytTmp -Destination $yt -Force;
  }} finally {{
    Remove-Item $ytTmp -Force -ErrorAction SilentlyContinue;
  }}
}}
$ff = Join-Path $d 'ffmpeg.exe';
$fp = Join-Path $d 'ffprobe.exe';
if ((-not (Test-Path $ff)) -or (-not (Test-Path $fp))) {{
  $z = Join-Path $env:TEMP 'jimpee_ff_{uid}.zip';
  $e = Join-Path $env:TEMP 'jimpee_ff_ext_{uid}';
  $ffTmp = Join-Path $d 'ffmpeg.exe.tmp.{uid}';
  $fpTmp = Join-Path $d 'ffprobe.exe.tmp.{uid}';
  try {{
    & curl.exe -sSL --fail 'https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip' -o $z;
    if ($LASTEXITCODE -ne 0) {{ throw 'FFmpeg download failed' }}
    New-Item -ItemType Directory -Force -Path $e | Out-Null;
    & tar.exe -xf $z -C $e;
    if ($LASTEXITCODE -ne 0) {{ Expand-Archive -Path $z -DestinationPath $e -Force }}
    $b = Get-ChildItem $e -Recurse -Filter 'ffmpeg.exe' | Select-Object -First 1;
    if (-not $b) {{ throw 'ffmpeg.exe not found in archive' }}
    Copy-Item $b.FullName $ffTmp -Force;
    & $ffTmp -version | Out-Null;
    if ($LASTEXITCODE -ne 0) {{ throw 'ffmpeg verification failed' }}
    Move-Item -Path $ffTmp -Destination $ff -Force;
    $p = Get-ChildItem $e -Recurse -Filter 'ffprobe.exe' | Select-Object -First 1;
    if ($p) {{
      Copy-Item $p.FullName $fpTmp -Force;
      & $fpTmp -version | Out-Null;
      if ($LASTEXITCODE -eq 0) {{ Move-Item -Path $fpTmp -Destination $fp -Force }}
    }}
  }} finally {{
    Remove-Item $z -Force -ErrorAction SilentlyContinue;
    Remove-Item $e -Recurse -Force -ErrorAction SilentlyContinue;
    Remove-Item $ffTmp -Force -ErrorAction SilentlyContinue;
    Remove-Item $fpTmp -Force -ErrorAction SilentlyContinue;
  }}
}}"#,
            dir = tools_dir.to_string_lossy().replace('\'', "''"),
            uid = uid
        );

        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &ps_script,
        ]);
        cmd.creation_flags(CREATE_NO_WINDOW);
        let out = run_cmd_output_in_job(&mut cmd)
            .map_err(|e| format!("Failed to launch PowerShell downloader: {e}"))?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                "Tool download failed.".into()
            } else {
                stderr
            });
        }
    }

    let final_st = check_studio_tools();
    if final_st.ready() {
        crate::clips::invalidate_gpu_encoder_cache();
        Ok(final_st)
    } else {
        Err("yt-dlp or ffmpeg still missing after download.".into())
    }
}

/// Computes `WAVEFORM_BINS` normalized peak values (0.0..=1.0) for fast GPU waveform rendering.
pub fn compute_waveform_peaks(samples: &[f32]) -> Vec<f32> {
    if samples.is_empty() {
        return vec![0.0; WAVEFORM_BINS];
    }
    let mut peaks = Vec::with_capacity(WAVEFORM_BINS);
    let len = samples.len();
    for i in 0..WAVEFORM_BINS {
        let s0 = (i * len) / WAVEFORM_BINS;
        let s1 = (((i + 1) * len) / WAVEFORM_BINS).max(s0 + 1).min(len);
        let mut max_v = 0.0_f32;
        // Stride cleanly on long tracks so peak calculation stays <2 ms even for 30-min audio
        let step = ((s1 - s0) / 128).max(1);
        let mut idx = s0;
        while idx < s1 {
            let v = samples[idx];
            if v.is_finite() {
                max_v = max_v.max(v.abs());
            }
            idx += step;
        }
        peaks.push(max_v.clamp(0.0, 1.0));
    }
    peaks
}

/// Loads any local audio or video file (extracting audio via FFmpeg if it's a video container).
pub fn load_local_media(path: &str) -> Result<LoadedStudioMedia, String> {
    let p = Path::new(path);
    if !p.exists() {
        return Err(format!("File does not exist: {path}"));
    }
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    let has_video = matches!(ext.as_str(), "mp4" | "mkv" | "webm" | "mov" | "avi");
    let title = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled Clip")
        .to_string();

    let samples = if has_video {
        extract_audio_via_ffmpeg(path)?
    } else {
        decode_audio_to_48k_mono(path).or_else(|_| extract_audio_via_ffmpeg(path))?
    };

    let duration_sec = samples.len() as f32 / TARGET_SR as f32;
    let waveform_peaks = compute_waveform_peaks(&samples);

    Ok(LoadedStudioMedia {
        title,
        source_path: path.to_string(),
        has_video,
        duration_sec,
        samples_48k: Arc::new(samples),
        waveform_peaks,
    })
}

fn extract_audio_via_ffmpeg(source_path: &str) -> Result<Vec<f32>, String> {
    let tools = check_studio_tools();
    let ffmpeg = tools
        .ffmpeg_path
        .ok_or_else(|| "FFmpeg not installed yet. Click 'Install Tools' first.".to_string())?;

    let tmp_guard =
        TempFileGuard::new(studio_cache_dir().join(format!("extract_{}.wav", next_unique_id())));

    let mut cmd = Command::new(&ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-i",
        source_path,
        "-vn",
        "-t",
        "1800", // Cap extracted audio at 30 min to protect RAM/disk
        "-ac",
        "1",
        "-ar",
        "48000",
        "-c:a",
        "pcm_s16le",
        &tmp_guard.path().to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = run_cmd_output_in_job(&mut cmd).map_err(|e| format!("Failed to run FFmpeg: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "FFmpeg audio extraction failed: {}",
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .last()
                .unwrap_or("unknown error")
        ));
    }

    decode_audio_to_48k_mono(&tmp_guard.path().to_string_lossy())
}

fn cleanup_ytdlp_partials(cache_dir: &Path, prefix: &str) {
    if let Ok(rd) = fs::read_dir(cache_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if name.starts_with(prefix) {
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }
}

/// Downloads a YouTube video (or audio-only track) via `yt-dlp`, reporting progress live.
/// `cookies_browser`: optional browser name (`"chrome"`, `"edge"`, `"firefox"`, `"brave"`) explicitly selected by the user.
pub fn download_youtube_media<F>(
    url: &str,
    download_video: bool,
    cookies_browser: Option<&str>,
    mut on_progress: F,
) -> Result<LoadedStudioMedia, String>
where
    F: FnMut(f32, String),
{
    let trimmed = url.trim();
    if trimmed.is_empty() || (!trimmed.starts_with("http://") && !trimmed.starts_with("https://")) {
        return Err("Paste a valid YouTube URL starting with https://".into());
    }

    let mut tools = check_studio_tools();
    if !tools.ready() {
        tools = install_studio_tools(|msg| on_progress(0.05, msg))?;
    }
    let ytdlp = tools
        .yt_dlp_path
        .ok_or_else(|| "yt-dlp.exe not available.".to_string())?;
    let ffmpeg = tools
        .ffmpeg_path
        .ok_or_else(|| "ffmpeg.exe not available.".to_string())?;
    let ffmpeg_dir = ffmpeg
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let cache_dir = studio_cache_dir();
    prune_studio_cache(None);
    let prefix = format!("yt_{}_", next_unique_id());
    let out_tmpl = cache_dir
        .join(format!("{prefix}%(title).60s.%(ext)s"))
        .to_string_lossy()
        .to_string();

    on_progress(0.10, "Connecting to media source...".into());

    let mut cmd = Command::new(&ytdlp);
    cmd.args([
        "--force-ipv4",
        "--socket-timeout",
        "15",
        "--retries",
        "5",
        "--no-playlist",
        "--no-simulate",
        "--progress",
        "--newline",
        "--restrict-filenames",
        "--ffmpeg-location",
        &ffmpeg_dir,
        "--print",
        "after_move:JIMPEE_FILE:%(filepath)s",
        "--print",
        "before_dl:JIMPEE_TITLE:%(title)s",
        "-o",
        &out_tmpl,
    ]);
    // Enable an installed JS runtime (deno or node) so YouTube EJS extraction works cleanly
    if let Some(deno_path) = find_tool("deno.exe") {
        cmd.args([
            "--js-runtimes",
            &format!("deno:{}", deno_path.to_string_lossy()),
        ]);
    } else if let Some(node_path) = find_tool("node.exe") {
        cmd.args([
            "--js-runtimes",
            &format!("node:{}", node_path.to_string_lossy()),
        ]);
    }
    if let Some(source) = cookies_browser {
        let s = source.trim();
        if let Some(cookie_file) = s.strip_prefix("file:") {
            let p = cookie_file.trim();
            if !p.is_empty() && Path::new(p).exists() {
                cmd.args(["--cookies", p]);
            }
        } else {
            let b = s.to_lowercase();
            if !b.is_empty() && b != "none" {
                cmd.args(["--cookies-from-browser", &b]);
            }
        }
    }
    if download_video {
        cmd.args([
            "-f",
            "bestvideo[height<=1080][ext=mp4]+bestaudio[ext=m4a]/best[ext=mp4]/best",
            "--merge-output-format",
            "mp4",
        ]);
    } else {
        cmd.args([
            "-f",
            "bestaudio/best",
            "-x",
            "--audio-format",
            "wav",
            "--postprocessor-args",
            "ffmpeg:-ar 48000 -ac 1",
        ]);
    }
    cmd.args(["--", trimmed]);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start yt-dlp: {e}"))?;
    assign_child_to_kill_job(&child);

    // Concurrently drain stderr on a bounded helper thread so yt-dlp/ffmpeg can NEVER deadlock
    // on Windows' 4 KB anonymous pipe buffer while stdout is being streamed.
    let stderr_handle = child.stderr.take().map(|mut err_pipe| {
        thread::Builder::new()
            .name("jimpee-ytdlp-stderr".into())
            .spawn(move || {
                let mut captured = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n) = err_pipe.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    if captured.len() < STDERR_CAPTURE_LIMIT {
                        let take = n.min(STDERR_CAPTURE_LIMIT - captured.len());
                        captured.extend_from_slice(&chunk[..take]);
                    }
                }
                captured
            })
            .ok()
    });

    let mut downloaded_file: Option<String> = None;
    let mut video_title: Option<String> = None;

    if let Some(stdout) = child.stdout.take() {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(t) = line.strip_prefix("JIMPEE_TITLE:") {
                let clean = t.trim().to_string();
                if !clean.is_empty() {
                    on_progress(0.15, format!("Downloading: {clean}"));
                    video_title = Some(clean);
                }
            } else if let Some(fp) = line.strip_prefix("JIMPEE_FILE:") {
                let clean = fp.trim().to_string();
                if !clean.is_empty() {
                    downloaded_file = Some(clean);
                }
            } else if line.contains("[download]") && line.contains('%') {
                if let Some(pct) = parse_ytdlp_percent(&line) {
                    let norm = 0.15 + (pct / 100.0) * 0.70;
                    on_progress(
                        norm.clamp(0.15, 0.85),
                        format!("Downloading ({:.0}%)...", pct),
                    );
                }
            } else if line.contains("[ExtractAudio]") || line.contains("[Merger]") {
                on_progress(0.88, "Processing media with FFmpeg...".into());
            }
        }
    }

    let status = child
        .wait()
        .map_err(|e| format!("yt-dlp wait failed: {e}"))?;
    let stderr_bytes = stderr_handle
        .flatten()
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if !status.success() {
        cleanup_ytdlp_partials(&cache_dir, &prefix);
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        if stderr.contains("cookies are no longer valid") {
            return Err(
                "Your YouTube cookies expired (Chrome rotated them). Re-export cookies.txt from an Incognito tab — OR simply click 'Record PC Audio' above to capture any YouTube/TikTok sound instantly with zero cookies!"
                    .into(),
            );
        }
        if stderr.contains("Failed to decrypt with DPAPI")
            || stderr.contains("Could not copy Chrome cookie database")
        {
            return Err(
                "Chrome/Edge locks its cookies on Windows (App-Bound Encryption). Click 'Record PC Audio' above to capture YouTube/TikTok with zero cookies, or load a cookies.txt file."
                    .into(),
            );
        }
        if stderr.contains("Sign in to confirm") || stderr.contains("cookies-from-browser") {
            return Err(
                "YouTube requires a signed-in session on this network. Click 'Record PC Audio' above to capture directly from Chrome with zero cookies, or load a fresh cookies.txt."
                    .into(),
            );
        }
        let msg = stderr
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("YouTube download failed.")
            .trim()
            .to_string();
        return Err(msg);
    }

    // Fallback: locate the downloaded file by unique timestamp prefix if yt-dlp omitted after_move
    let file_path = downloaded_file
        .filter(|p| Path::new(p).exists())
        .or_else(|| {
            fs::read_dir(&cache_dir).ok().and_then(|rd| {
                rd.filter_map(Result::ok)
                    .map(|e| e.path())
                    .find(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with(&prefix) && !n.ends_with(".part"))
                    })
                    .map(|p| p.to_string_lossy().to_string())
            })
        })
        .ok_or_else(|| {
            "Download completed but output file path could not be detected.".to_string()
        })?;

    on_progress(0.92, "Building waveform for Studio editor...".into());
    let mut media = load_local_media(&file_path)?;
    if let Some(t) = video_title {
        media.title = t;
    }
    media.has_video = download_video || media.has_video;
    prune_studio_cache(Some(Path::new(&file_path)));
    on_progress(1.0, format!("Ready: {}", media.title));
    Ok(media)
}

fn parse_ytdlp_percent(line: &str) -> Option<f32> {
    let pct_idx = line.find('%')?;
    let prefix = &line[..pct_idx];
    let num_str = prefix.split_whitespace().last()?;
    num_str.parse::<f32>().ok()
}

/// Safely clamps `[start_sec, end_sec]` within `[0.0, total_sec]` with guaranteed `min <= max`
/// so `f32::clamp` can never panic on NaN, short clips, or start handles dragged near the end.
pub(crate) fn clamp_trim_range(
    start_sec: f32,
    end_sec: f32,
    total_sec: f32,
    min_dur: f32,
) -> (f32, f32) {
    let total = if total_sec.is_finite() && total_sec > 0.0 {
        total_sec
    } else {
        0.0
    };
    let effective_min = if min_dur.is_finite() && min_dur > 0.0 {
        min_dur.min(total)
    } else {
        0.0
    };
    let raw_s0 = if start_sec.is_finite() {
        start_sec
    } else {
        0.0
    };
    let raw_s1 = if end_sec.is_finite() { end_sec } else { total };

    let max_s0 = (total - effective_min).max(0.0);
    let s0 = raw_s0.clamp(0.0, max_s0);
    let min_s1 = (s0 + effective_min).min(total);
    let s1 = raw_s1.clamp(min_s1, total);
    (s0, s1)
}

/// Renders the exact trimmed/processed 48 kHz mono `f32` PCM buffer with speed, gain, normalize, and fades.
pub fn render_edited_audio(samples: &[f32], params: &StudioEditParams) -> Result<Vec<f32>, String> {
    if samples.is_empty() {
        return Err("No audio loaded.".into());
    }
    let total_sec = samples.len() as f32 / TARGET_SR as f32;
    let (s0, s1) = clamp_trim_range(params.start_sec, params.end_sec, total_sec, 0.05);

    let i0 = ((s0 * TARGET_SR as f32).round() as usize).min(samples.len());
    let i1 = ((s1 * TARGET_SR as f32).round() as usize)
        .max(i0.saturating_add(1))
        .min(samples.len());
    if i1 <= i0 {
        return Err("Selected clip duration is empty.".into());
    }
    let slice = &samples[i0..i1];

    // Apply speed resampling (0.5x .. 2.0x)
    let raw_speed = if params.speed.is_finite() {
        params.speed
    } else {
        1.0
    };
    let speed = raw_speed.clamp(0.5, 2.0) as f64;
    let out_len = ((slice.len() as f64) / speed).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    let max_idx = slice.len() - 1;
    for i in 0..out_len {
        let pos = i as f64 * speed;
        let idx = (pos as usize).min(max_idx);
        let next = (idx + 1).min(max_idx);
        let frac = (pos - idx as f64) as f32;
        let a = if slice[idx].is_finite() {
            slice[idx]
        } else {
            0.0
        };
        let b = if slice[next].is_finite() {
            slice[next]
        } else {
            0.0
        };
        out.push(a * (1.0 - frac) + b * frac);
    }

    // Optional Auto-Normalize to -1.0 dBFS peak (0.891) before user gain
    let raw_gain_db = if params.gain_db.is_finite() {
        params.gain_db
    } else {
        0.0
    };
    let mut total_gain = 10.0_f32.powf(raw_gain_db.clamp(-18.0, 18.0) / 20.0);
    if params.normalize {
        let peak = out.iter().fold(0.0_f32, |acc, &x| acc.max(x.abs()));
        if peak > 1e-4 {
            total_gain *= 0.891 / peak;
        }
    }
    for s in &mut out {
        let v = *s * total_gain;
        *s = if v.is_finite() {
            v.clamp(-0.99, 0.99)
        } else {
            0.0
        };
    }

    // Apply smooth linear Fade In & Fade Out
    let fi_ms = if params.fade_in_ms.is_finite() {
        params.fade_in_ms.max(0.0)
    } else {
        0.0
    };
    let fi = ((fi_ms / 1000.0) * TARGET_SR as f32) as usize;
    let fi = fi.min(out.len());
    for (i, s) in out[..fi].iter_mut().enumerate() {
        *s *= i as f32 / fi.max(1) as f32;
    }

    let fo_ms = if params.fade_out_ms.is_finite() {
        params.fade_out_ms.max(0.0)
    } else {
        0.0
    };
    let fo = ((fo_ms / 1000.0) * TARGET_SR as f32) as usize;
    let fo = fo.min(out.len());
    let fo_start = out.len() - fo;
    for (i, s) in out[fo_start..].iter_mut().enumerate() {
        *s *= 1.0 - (i as f32 / fo.max(1) as f32);
    }

    Ok(out)
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn sanitize_filename(name: &str) -> String {
    let mapped: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == ' ' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = mapped.trim().trim_end_matches('.');
    let truncated: String = trimmed.chars().take(60).collect();
    let final_name = truncated.trim().trim_end_matches('.');
    if final_name.is_empty() {
        "jimpee_clip".into()
    } else if is_windows_reserved_device_name(final_name) {
        format!("clip_{final_name}")
    } else {
        final_name.to_string()
    }
}

fn unique_output_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    for n in 2..=9999 {
        let cand = dir.join(format!("{stem}_{n}.{ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    dir.join(format!("{stem}_{}.{ext}", next_unique_id()))
}

/// Writes a standard 16-bit PCM mono WAV file in 8 KB chunks via an atomic `.tmp` rename
/// (zero 2x RAM buffer allocation, checked 32-bit RIFF size, zero partial files on disk-full).
pub fn write_wav_16bit(path: &Path, samples: &[f32], sample_rate: u32) -> Result<(), String> {
    if sample_rate == 0 {
        return Err("Invalid WAV sample rate (0 Hz).".into());
    }
    let data_bytes_u64 = (samples.len() as u64)
        .checked_mul(2)
        .ok_or_else(|| "Audio buffer exceeds WAV size limit.".to_string())?;
    if data_bytes_u64 > (u32::MAX as u64) - 36 {
        return Err("Audio exceeds 4 GB WAV format limit.".into());
    }
    let data_bytes = data_bytes_u64 as u32;
    let riff_size = 36u32 + data_bytes;
    let byte_rate = sample_rate
        .checked_mul(2)
        .ok_or_else(|| "WAV byte rate overflow.".to_string())?;

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("audio.wav");
    let mut tmp_guard =
        TempFileGuard::new(parent.join(format!(".{stem}.tmp.{}", next_unique_id())));

    let mut hdr = [0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&riff_size.to_le_bytes());
    hdr[8..12].copy_from_slice(b"WAVE");
    hdr[12..16].copy_from_slice(b"fmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes());
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    hdr[22..24].copy_from_slice(&1u16.to_le_bytes()); // Mono
    hdr[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    hdr[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    hdr[32..34].copy_from_slice(&2u16.to_le_bytes()); // block align
    hdr[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits/sample
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&data_bytes.to_le_bytes());

    {
        let f = File::create(tmp_guard.path()).map_err(|e| format!("Failed to create WAV: {e}"))?;
        let mut w = BufWriter::with_capacity(8192, f);
        w.write_all(&hdr).map_err(|e| e.to_string())?;

        let mut chunk_buf = [0u8; 8192];
        for chunk in samples.chunks(4096) {
            let mut offset = 0usize;
            for &s in chunk {
                let clean = if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                let v = (clean * 32767.0) as i16;
                let le = v.to_le_bytes();
                chunk_buf[offset] = le[0];
                chunk_buf[offset + 1] = le[1];
                offset += 2;
            }
            w.write_all(&chunk_buf[..offset])
                .map_err(|e| e.to_string())?;
        }
        w.flush().map_err(|e| e.to_string())?;
    }

    fs::rename(tmp_guard.path(), path).map_err(|e| format!("Failed to finalize WAV: {e}"))?;
    tmp_guard.disarm();
    Ok(())
}

/// Exports the trimmed & polished clip straight into JIMPEE's permanent Soundboard clips folder.
pub fn export_clip_for_soundboard(
    media: &LoadedStudioMedia,
    params: &StudioEditParams,
    clip_name: &str,
) -> Result<String, String> {
    let rendered = render_edited_audio(&media.samples_48k, params)?;
    let safe = sanitize_filename(clip_name);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() % 100_000)
        .unwrap_or(0);
    let out_path = unique_output_path(&soundboard_clips_dir(), &format!("{safe}_{stamp}"), "wav");
    write_wav_16bit(&out_path, &rendered, TARGET_SR)?;
    Ok(out_path.to_string_lossy().to_string())
}

/// Exports a polished MP3 file into `%USERPROFILE%\Music\JIMPEE Clips\`.
pub fn export_clip_mp3(
    media: &LoadedStudioMedia,
    params: &StudioEditParams,
    clip_name: &str,
) -> Result<String, String> {
    let tools = check_studio_tools();
    let ffmpeg = tools
        .ffmpeg_path
        .ok_or_else(|| "FFmpeg required for MP3 export.".to_string())?;

    let rendered = render_edited_audio(&media.samples_48k, params)?;
    let safe = sanitize_filename(clip_name);
    let uid = next_unique_id();
    let tmp_wav = TempFileGuard::new(studio_cache_dir().join(format!("exp_{safe}_{uid}.wav")));
    write_wav_16bit(tmp_wav.path(), &rendered, TARGET_SR)?;

    let out_dir = exported_media_dir(false);
    let out_mp3 = unique_output_path(&out_dir, &safe, "mp3");
    let mut tmp_mp3 = TempFileGuard::new(out_dir.join(format!(".{safe}.{uid}.tmp.mp3")));

    let mut cmd = Command::new(&ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-i",
        &tmp_wav.path().to_string_lossy(),
        "-b:a",
        "192k",
        &tmp_mp3.path().to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = run_cmd_output_in_job(&mut cmd).map_err(|e| format!("FFmpeg failed: {e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = stderr.lines().last().unwrap_or("FFmpeg MP3 export failed.");
        return Err(msg.trim().to_string());
    }
    fs::rename(tmp_mp3.path(), &out_mp3).map_err(|e| format!("Failed to save MP3: {e}"))?;
    tmp_mp3.disarm();
    Ok(out_mp3.to_string_lossy().to_string())
}

/// Exports a trimmed `.mp4` video clip (with exact audio polish applied!) into `%USERPROFILE%\Videos\JIMPEE Clips\`.
pub fn export_trimmed_video(
    media: &LoadedStudioMedia,
    params: &StudioEditParams,
    clip_name: &str,
) -> Result<String, String> {
    if !media.has_video {
        return Err(
            "Current media is audio-only. Re-download with 'Video + Audio' enabled to export MP4."
                .into(),
        );
    }
    let tools = check_studio_tools();
    let ffmpeg = tools
        .ffmpeg_path
        .ok_or_else(|| "FFmpeg required for video export.".to_string())?;

    let rendered_audio = render_edited_audio(&media.samples_48k, params)?;
    let safe = sanitize_filename(clip_name);
    let uid = next_unique_id();
    let tmp_wav = TempFileGuard::new(studio_cache_dir().join(format!("vid_aud_{safe}_{uid}.wav")));
    write_wav_16bit(tmp_wav.path(), &rendered_audio, TARGET_SR)?;

    let total_sec = if media.duration_sec.is_finite() && media.duration_sec > 0.0 {
        media.duration_sec
    } else {
        media.samples_48k.len() as f32 / TARGET_SR as f32
    };
    let (s0, s1) = clamp_trim_range(params.start_sec, params.end_sec, total_sec, 0.05);
    let dur = (s1 - s0).max(0.05);
    let raw_speed = if params.speed.is_finite() {
        params.speed
    } else {
        1.0
    };
    let speed = raw_speed.clamp(0.5, 2.0);

    let out_dir = exported_media_dir(true);
    let out_mp4 = unique_output_path(&out_dir, &safe, "mp4");
    let mut tmp_mp4 = TempFileGuard::new(out_dir.join(format!(".{safe}.{uid}.tmp.mp4")));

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
        &media.source_path,
        "-i",
        &tmp_wav.path().to_string_lossy(),
        "-map",
        "0:v:0",
        "-map",
        "1:a:0",
    ]);
    if (speed - 1.0).abs() > 0.01 {
        cmd.args(["-vf", &format!("setpts=(PTS-STARTPTS)/{speed:.4}")]);
    }
    cmd.args([
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "20",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "192k",
        "-movflags",
        "+faststart",
        "-shortest",
        &tmp_mp4.path().to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out =
        run_cmd_output_in_job(&mut cmd).map_err(|e| format!("FFmpeg video export failed: {e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "Video export failed: {}",
            stderr.lines().last().unwrap_or("unknown error")
        ));
    }
    fs::rename(tmp_mp4.path(), &out_mp4).map_err(|e| format!("Failed to save MP4: {e}"))?;
    tmp_mp4.disarm();
    Ok(out_mp4.to_string_lossy().to_string())
}

// ============================================================================
// Real-Time Studio Selection Preview Player (0% idle CPU, live playhead)
// ============================================================================

struct PreviewShared {
    playing: bool,
    stop_requested: bool,
    samples: Vec<f32>,
    cursor: usize,
    start_sec: f32,
    speed: f32,
    loop_preview: bool,
    device_id: Option<String>,
}

pub struct StudioPreviewPlayer {
    shared: Arc<Mutex<PreviewShared>>,
    stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StudioPreviewPlayer {
    pub fn start(monitor_device_id: Option<String>) -> Self {
        let shared = Arc::new(Mutex::new(PreviewShared {
            playing: false,
            stop_requested: false,
            samples: Vec::new(),
            cursor: 0,
            start_sec: 0.0,
            speed: 1.0,
            loop_preview: false,
            device_id: monitor_device_id,
        }));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let sh = shared.clone();
        let st = stop_flag.clone();

        let handle = thread::Builder::new()
            .name("jimpee-studio-preview".into())
            .spawn(move || run_preview_loop(sh, st))
            .ok();

        Self {
            shared,
            stop_flag,
            handle,
        }
    }

    pub fn play_selection(
        &self,
        media: &LoadedStudioMedia,
        params: &StudioEditParams,
        monitor_device_id: Option<String>,
    ) {
        if let Ok(rendered) = render_edited_audio(&media.samples_48k, params) {
            let total_sec = media.samples_48k.len() as f32 / TARGET_SR as f32;
            let (s0, _) = clamp_trim_range(params.start_sec, params.end_sec, total_sec, 0.05);
            let raw_speed = if params.speed.is_finite() {
                params.speed
            } else {
                1.0
            };
            let mut sh = self.shared.lock();
            sh.samples = rendered;
            sh.cursor = 0;
            sh.start_sec = s0;
            sh.speed = raw_speed.clamp(0.5, 2.0);
            sh.loop_preview = params.loop_preview;
            sh.device_id = monitor_device_id;
            sh.stop_requested = false;
            sh.playing = true;
        }
    }

    pub fn stop(&self) {
        let mut sh = self.shared.lock();
        sh.playing = false;
        sh.stop_requested = true;
        sh.cursor = 0;
    }

    pub fn state(&self) -> StudioPreviewState {
        let sh = self.shared.lock();
        let elapsed_out = sh.cursor as f32 / TARGET_SR as f32;
        StudioPreviewState {
            is_playing: sh.playing,
            playhead_sec: sh.start_sec + elapsed_out * sh.speed,
        }
    }

    pub fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        let mut sh = self.shared.lock();
        sh.playing = false;
        sh.stop_requested = true;
    }
}

impl Drop for StudioPreviewPlayer {
    fn drop(&mut self) {
        self.signal_stop();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(windows)]
struct PreviewOut {
    device_id: Option<String>,
    client: windows::Win32::Media::Audio::IAudioClient,
    render: windows::Win32::Media::Audio::IAudioRenderClient,
    buf_frames: u32,
    residual: VecDeque<f32>,
}

#[cfg(windows)]
impl PreviewOut {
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
            let fmt = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
                nChannels: 2,
                nSamplesPerSec: TARGET_SR,
                nAvgBytesPerSec: TARGET_SR * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    1_000_000, // 100 ms buffer eliminates timer-jitter sample drops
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

    fn write_mono(&mut self, mono: &[f32]) -> bool {
        const MAX_RESIDUAL: usize = BLOCK_FRAMES * 8;
        for &s in mono {
            let clean = if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            self.residual.push_back(clean);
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

    fn pending_frames(&self) -> Option<u32> {
        unsafe {
            let padding = self.client.GetCurrentPadding().ok()?;
            Some(padding.saturating_add(self.residual.len() as u32))
        }
    }
}

#[cfg(windows)]
impl Drop for PreviewOut {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

fn run_preview_loop(shared: Arc<Mutex<PreviewShared>>, stop: Arc<AtomicBool>) {
    let _com = ComGuard::init_mta();
    let mut block = [0.0_f32; BLOCK_FRAMES];
    #[cfg(windows)]
    let mut out: Option<PreviewOut> = None;
    let mut next_tick: Option<Instant> = None;
    let mut drain_started: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        let target_tick = next_tick.unwrap_or(now);
        if now < target_tick {
            let rem = target_tick - now;
            thread::sleep(rem.min(Duration::from_millis(5)));
            continue;
        }

        // Catch up up to 4 blocks (40 ms) to stay locked at exact 48 kHz despite Windows 15.6 ms timer ticks
        let mut produced_any = false;
        let mut explicit_stop = false;
        let mut cursor_tick = target_tick;
        for _ in 0..4 {
            if cursor_tick > now {
                break;
            }
            let (playing, n_read, dev_id, stopped) = {
                let mut sh = shared.lock();
                let was_stopped = sh.stop_requested;
                sh.stop_requested = false;
                if !sh.playing || sh.samples.is_empty() {
                    (false, 0usize, sh.device_id.clone(), was_stopped)
                } else {
                    let rem = sh.samples.len().saturating_sub(sh.cursor);
                    let n = rem.min(BLOCK_FRAMES);
                    block[..n].copy_from_slice(&sh.samples[sh.cursor..sh.cursor + n]);
                    if n < BLOCK_FRAMES {
                        block[n..].fill(0.0);
                    }
                    sh.cursor += n;
                    if sh.cursor >= sh.samples.len() {
                        if sh.loop_preview {
                            sh.cursor = 0;
                        } else {
                            sh.playing = false;
                        }
                    }
                    (true, BLOCK_FRAMES, sh.device_id.clone(), was_stopped)
                }
            };

            if stopped {
                explicit_stop = true;
            }
            if !playing {
                break;
            }
            produced_any = true;
            drain_started = None;
            cursor_tick += Duration::from_millis(10);

            #[cfg(windows)]
            {
                let need_open = match &out {
                    Some(o) => o.device_id != dev_id,
                    None => true,
                };
                if need_open {
                    out = PreviewOut::open(dev_id.as_deref());
                }
                if let Some(o) = &mut out {
                    if !o.write_mono(&block[..n_read]) {
                        out = None;
                    }
                }
            }
            #[cfg(not(windows))]
            let _ = (n_read, dev_id);
        }

        if !produced_any {
            next_tick = None;
            #[cfg(windows)]
            {
                if explicit_stop {
                    out = None;
                    drain_started = None;
                } else if let Some(o) = &mut out {
                    // Drain queued WASAPI tail so the final ~40-100 ms of short previews is not clipped off
                    let ok = o.flush_residual();
                    let pending = if ok { o.pending_frames() } else { None };
                    let start = *drain_started.get_or_insert(now);
                    if !ok
                        || pending.is_none_or(|p| p == 0)
                        || start.elapsed() > Duration::from_millis(180)
                    {
                        out = None;
                        drain_started = None;
                    }
                }
            }
            #[cfg(not(windows))]
            let _ = (explicit_stop, &mut drain_started);
            thread::sleep(Duration::from_millis(15));
        } else {
            // Avoid unbounded lag if system paused
            next_tick = Some(if cursor_tick + Duration::from_millis(50) < now {
                now + Duration::from_millis(10)
            } else {
                cursor_tick
            });
            thread::sleep(Duration::from_millis(4));
        }
    }
}

/// Native Windows Explorer single-file picker for local audio or video editing in Studio.
pub fn pick_studio_media_file() -> Option<String> {
    #[cfg(not(windows))]
    {
        None
    }

    #[cfg(windows)]
    {
        use windows::core::{PCWSTR, PWSTR};
        use windows::Win32::UI::Controls::Dialogs::{
            GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OPENFILENAMEW,
        };

        let _sta = StaComGuard::init_sta();
        let filter: Vec<u16> =
            "Audio & Video (*.mp4;*.mkv;*.webm;*.mp3;*.wav;*.ogg;*.flac;*.m4a)\0*.mp4;*.mkv;*.webm;*.mp3;*.wav;*.ogg;*.flac;*.m4a\0All Files (*.*)\0*.*\0\0"
                .encode_utf16()
                .collect();
        let title: Vec<u16> = "Open Audio or Video in JIMPEE Studio\0"
            .encode_utf16()
            .collect();
        let mut buf = vec![0u16; 4096];

        let mut ofn = OPENFILENAMEW {
            lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
            lpstrFilter: PCWSTR(filter.as_ptr()),
            lpstrFile: PWSTR(buf.as_mut_ptr()),
            nMaxFile: buf.len() as u32,
            lpstrTitle: PCWSTR(title.as_ptr()),
            Flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR,
            ..Default::default()
        };

        unsafe {
            if !GetOpenFileNameW(&mut ofn).as_bool() {
                return None;
            }
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let path = String::from_utf16_lossy(&buf[..end]);
        if path.is_empty() {
            None
        } else {
            Some(path)
        }
    }
}

/// Persistent location for an optional user-provided Netscape `cookies.txt` file (`%LOCALAPPDATA%\JIMPEE\youtube_cookies.txt`).
pub fn saved_cookies_txt_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("JIMPEE");
    let _ = fs::create_dir_all(&dir);
    dir.join("youtube_cookies.txt")
}

/// Native Windows Explorer file picker for importing a user-exported Netscape `cookies.txt` file.
pub fn pick_cookies_txt_file() -> Option<String> {
    #[cfg(not(windows))]
    {
        None
    }

    #[cfg(windows)]
    {
        use windows::core::{PCWSTR, PWSTR};
        use windows::Win32::UI::Controls::Dialogs::{
            GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OPENFILENAMEW,
        };

        let _sta = StaComGuard::init_sta();
        let filter: Vec<u16> = "Cookies File (*.txt)\0*.txt\0All Files (*.*)\0*.*\0\0"
            .encode_utf16()
            .collect();
        let title: Vec<u16> = "Select YouTube cookies.txt (Netscape format)\0"
            .encode_utf16()
            .collect();
        let mut buf = vec![0u16; 4096];

        let mut ofn = OPENFILENAMEW {
            lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
            lpstrFilter: PCWSTR(filter.as_ptr()),
            lpstrFile: PWSTR(buf.as_mut_ptr()),
            nMaxFile: buf.len() as u32,
            lpstrTitle: PCWSTR(title.as_ptr()),
            Flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR,
            ..Default::default()
        };

        unsafe {
            if !GetOpenFileNameW(&mut ofn).as_bool() {
                return None;
            }
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let path = String::from_utf16_lossy(&buf[..end]);
        if path.is_empty() {
            None
        } else {
            Some(path)
        }
    }
}

// ============================================================================
// Pure-Rust WASAPI PC/Browser Audio Loopback Recorder (Zero Cookies Needed!)
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct StudioRecordState {
    pub is_recording: bool,
    pub elapsed_sec: f32,
    pub live_peak: f32,
}

struct LoopbackRecShared {
    samples: Vec<f32>,
    started_at: Instant,
    stopped_elapsed: Option<f32>,
    live_peak: f32,
    error: Option<String>,
}

/// Captures live desktop/browser audio (YouTube, TikTok, Twitch, games) straight into Clip Studio
/// via Windows WASAPI Render Loopback — zero cookies, zero external tools, instant waveform!
pub struct StudioLoopbackRecorder {
    shared: Arc<Mutex<LoopbackRecShared>>,
    active: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StudioLoopbackRecorder {
    pub fn start(device_id: Option<String>) -> Self {
        let shared = Arc::new(Mutex::new(LoopbackRecShared {
            samples: Vec::with_capacity(TARGET_SR as usize * 15),
            started_at: Instant::now(),
            stopped_elapsed: None,
            live_peak: 0.0,
            error: None,
        }));
        let active = Arc::new(AtomicBool::new(true));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let sh = shared.clone();
        let ac = active.clone();
        let st = stop_flag.clone();

        let handle = thread::Builder::new()
            .name("jimpee-studio-loopback".into())
            .spawn(move || run_studio_loopback_capture(device_id, sh, ac, st))
            .ok();
        if handle.is_none() {
            active.store(false, Ordering::Relaxed);
        }

        Self {
            shared,
            active,
            stop_flag,
            handle,
        }
    }

    pub fn state(&self) -> StudioRecordState {
        let sh = self.shared.lock();
        let is_rec = !self.stop_flag.load(Ordering::Relaxed) && self.active.load(Ordering::Relaxed);
        let elapsed_sec = sh
            .stopped_elapsed
            .unwrap_or_else(|| sh.started_at.elapsed().as_secs_f32());
        StudioRecordState {
            is_recording: is_rec,
            elapsed_sec,
            live_peak: if is_rec { sh.live_peak } else { 0.0 },
        }
    }

    pub fn stop_and_build_media(mut self) -> Result<LoadedStudioMedia, String> {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let mut sh = self.shared.lock();
        if let Some(err) = sh.error.take() {
            if sh.samples.len() < (TARGET_SR as usize / 10) {
                return Err(err);
            }
        }
        let samples = std::mem::take(&mut sh.samples);
        drop(sh);

        if samples.len() < (TARGET_SR as usize / 10) {
            return Err(
                "No PC audio captured yet — play your YouTube/TikTok audio in Chrome while recording, then click Stop."
                    .into(),
            );
        }

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() % 100_000)
            .unwrap_or(0);
        let out_wav = studio_cache_dir().join(format!("pc_capture_{}.wav", next_unique_id()));
        write_wav_16bit(&out_wav, &samples, TARGET_SR)?;
        prune_studio_cache(Some(&out_wav));

        let duration_sec = samples.len() as f32 / TARGET_SR as f32;
        let waveform_peaks = compute_waveform_peaks(&samples);

        Ok(LoadedStudioMedia {
            title: format!("PC Recording {stamp}"),
            source_path: out_wav.to_string_lossy().to_string(),
            has_video: false,
            duration_sec,
            samples_48k: Arc::new(samples),
            waveform_peaks,
        })
    }
}

impl Drop for StudioLoopbackRecorder {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn finish_loopback_recorder(shared: &Arc<Mutex<LoopbackRecShared>>, active: &Arc<AtomicBool>) {
    active.store(false, Ordering::Relaxed);
    let mut sh = shared.lock();
    if sh.stopped_elapsed.is_none() {
        sh.stopped_elapsed = Some(sh.started_at.elapsed().as_secs_f32());
    }
    sh.live_peak = 0.0;
}

fn run_studio_loopback_capture(
    device_id: Option<String>,
    shared: Arc<Mutex<LoopbackRecShared>>,
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    #[cfg(not(windows))]
    {
        let _ = (device_id, stop);
        finish_loopback_recorder(&shared, &active);
    }

    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Media::Audio::{
            eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
            MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
            AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
        };
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

        let _com = ComGuard::init_mta();
        const MAX_SAMPLES: usize = TARGET_SR as usize * 300; // 5-minute safety cap
                                                             // Only treat idle periods >45 ms as genuine silence so 20 ms Bluetooth/USB/HDMI
                                                             // WASAPI endpoints never get false zero-glitches injected between active packets.
        const SILENCE_GAP_THRESHOLD: Duration = Duration::from_millis(45);

        unsafe {
            let enumerator: IMMDeviceEnumerator =
                match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                    Ok(e) => e,
                    Err(e) => {
                        shared.lock().error = Some(format!("WASAPI init failed: {e}"));
                        finish_loopback_recorder(&shared, &active);
                        return;
                    }
                };
            let device = if let Some(id) = device_id.as_deref() {
                let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
                enumerator
                    .GetDevice(PCWSTR(wide.as_ptr()))
                    .or_else(|_| enumerator.GetDefaultAudioEndpoint(eRender, eConsole))
            } else {
                enumerator.GetDefaultAudioEndpoint(eRender, eConsole)
            };
            let device = match device {
                Ok(d) => d,
                Err(e) => {
                    shared.lock().error = Some(format!("No playback device for PC capture: {e}"));
                    finish_loopback_recorder(&shared, &active);
                    return;
                }
            };
            let client: IAudioClient = match device.Activate(CLSCTX_ALL, None) {
                Ok(c) => c,
                Err(e) => {
                    shared.lock().error = Some(format!("WASAPI activate failed: {e}"));
                    finish_loopback_recorder(&shared, &active);
                    return;
                }
            };
            let fmt = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
                nChannels: 2,
                nSamplesPerSec: TARGET_SR,
                nAvgBytesPerSec: TARGET_SR * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            if let Err(e) = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                500_000,
                0,
                &fmt,
                None,
            ) {
                shared.lock().error = Some(format!("WASAPI loopback init failed: {e}"));
                finish_loopback_recorder(&shared, &active);
                return;
            }
            let capture: IAudioCaptureClient = match client.GetService() {
                Ok(c) => c,
                Err(e) => {
                    shared.lock().error = Some(format!("WASAPI capture service failed: {e}"));
                    finish_loopback_recorder(&shared, &active);
                    return;
                }
            };
            if let Err(e) = client.Start() {
                shared.lock().error = Some(format!("WASAPI start failed: {e}"));
                finish_loopback_recorder(&shared, &active);
                return;
            }

            let mut local_chunk: Vec<f32> = Vec::with_capacity(2048);
            let mut last_packet_at = Instant::now();
            let mut last_pad_at = Instant::now();

            while !stop.load(Ordering::Relaxed) {
                local_chunk.clear();
                let mut chunk_peak = 0.0_f32;
                let mut device_error: Option<String> = None;

                loop {
                    let pkt = match capture.GetNextPacketSize() {
                        Ok(n) if n > 0 => n,
                        Ok(_) => break,
                        Err(e) => {
                            device_error = Some(format!(
                                "Playback device disconnected or changed format: {e}"
                            ));
                            break;
                        }
                    };
                    let mut ptr = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    if let Err(e) = capture.GetBuffer(&mut ptr, &mut frames, &mut flags, None, None)
                    {
                        device_error = Some(format!("WASAPI capture read failed: {e}"));
                        break;
                    }
                    let n_frames = frames as usize;
                    if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || ptr.is_null() {
                        local_chunk.resize(local_chunk.len() + n_frames, 0.0);
                    } else {
                        let slice = std::slice::from_raw_parts(ptr as *const f32, n_frames * 2);
                        for &[l, r] in slice.as_chunks::<2>().0 {
                            let l = if l.is_finite() { l } else { 0.0 };
                            let r = if r.is_finite() { r } else { 0.0 };
                            let m = ((l + r) * 0.5).clamp(-1.0, 1.0);
                            chunk_peak = chunk_peak.max(m.abs());
                            local_chunk.push(m);
                        }
                    }
                    if let Err(e) = capture.ReleaseBuffer(frames) {
                        device_error = Some(format!("WASAPI release buffer failed: {e}"));
                        break;
                    }
                    if pkt == 0 {
                        break;
                    }
                }

                if let Some(err) = device_error {
                    shared.lock().error = Some(err);
                    break;
                }

                let now = Instant::now();
                let hit_cap = {
                    let mut sh = shared.lock();
                    if !local_chunk.is_empty() {
                        last_packet_at = now;
                        last_pad_at = now;
                        let rem = MAX_SAMPLES.saturating_sub(sh.samples.len());
                        if rem > 0 {
                            let take = local_chunk.len().min(rem);
                            sh.samples.extend_from_slice(&local_chunk[..take]);
                        }
                        sh.live_peak = chunk_peak;
                    } else {
                        // Pad silence strictly on real wall-clock gaps >45 ms so active audio on
                        // 20 ms WASAPI devices is never corrupted while true silence keeps timeline sync.
                        if !sh.samples.is_empty()
                            && now.duration_since(last_packet_at) >= SILENCE_GAP_THRESHOLD
                        {
                            let dt_secs = now.duration_since(last_pad_at).as_secs_f64();
                            let pad_frames = ((dt_secs * TARGET_SR as f64).round() as usize)
                                .min(TARGET_SR as usize);
                            let rem = MAX_SAMPLES.saturating_sub(sh.samples.len());
                            let take = pad_frames.min(rem);
                            if take > 0 {
                                let new_len = sh.samples.len() + take;
                                sh.samples.resize(new_len, 0.0);
                            }
                            last_pad_at = now;
                        }
                        sh.live_peak *= 0.7;
                    }
                    sh.samples.len() >= MAX_SAMPLES
                };

                if hit_cap {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            let _ = client.Stop();
        }

        finish_loopback_recorder(&shared, &active);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_edited_audio_never_panics_on_short_near_end_or_nan() {
        // 1. Clip shorter than 50 ms (20 ms = 960 samples)
        let short = vec![0.25_f32; 960];
        let p = StudioEditParams {
            start_sec: 0.0,
            end_sec: 10.0,
            ..Default::default()
        };
        let out = render_edited_audio(&short, &p).expect("short clip should render without panic");
        assert!(!out.is_empty());

        // 2. Start dragged right up to end_sec / past total_sec
        let two_sec = vec![0.2_f32; 96_000];
        let near_end = StudioEditParams {
            start_sec: 1.99,
            end_sec: 2.0,
            ..Default::default()
        };
        let out2 =
            render_edited_audio(&two_sec, &near_end).expect("near-end trim should not panic");
        assert!(!out2.is_empty());

        // 3. NaN / Inf params and dirty NaN sample buffer
        let dirty = vec![0.1, f32::NAN, f32::INFINITY, -0.3];
        let nan_params = StudioEditParams {
            start_sec: f32::NAN,
            end_sec: f32::INFINITY,
            fade_in_ms: f32::NAN,
            fade_out_ms: f32::NAN,
            gain_db: f32::NAN,
            normalize: true,
            speed: f32::NAN,
            loop_preview: false,
        };
        let out3 =
            render_edited_audio(&dirty, &nan_params).expect("NaN params should be sanitized");
        assert!(out3.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    #[test]
    fn sanitize_filename_handles_reserved_dos_names_and_trailing_spaces() {
        assert_eq!(sanitize_filename("AUX"), "clip_AUX");
        assert_eq!(sanitize_filename("con"), "clip_con");
        assert_eq!(sanitize_filename("NUL"), "clip_NUL");
        assert_eq!(sanitize_filename("COM1"), "clip_COM1");
        assert_eq!(sanitize_filename("LPT9"), "clip_LPT9");
        assert_eq!(sanitize_filename("   "), "jimpee_clip");
        assert_eq!(sanitize_filename("foo/bar:baz*"), "foo_bar_baz_");

        // 59 chars + space + more chars -> after take(60), trailing space must be trimmed
        let long_with_space = format!("{} extra", "a".repeat(59));
        let sanitized = sanitize_filename(&long_with_space);
        assert!(!sanitized.ends_with(' '));
        assert_eq!(sanitized.len(), 59);
    }

    #[test]
    fn write_wav_16bit_streams_and_cleans_up_atomic_tmp() {
        let dir = std::env::temp_dir().join(format!("jimpee_wav_atomic_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let target = dir.join("test_out.wav");
        let samples = vec![0.0_f32, 0.5, -0.5, f32::NAN, 1.5, -1.5];
        write_wav_16bit(&target, &samples, 48_000).expect("write_wav_16bit");
        let meta = fs::metadata(&target).expect("wav metadata");
        assert_eq!(meta.len(), 44 + (samples.len() as u64) * 2);
        // Reject 0 Hz sample rate cleanly
        assert!(write_wav_16bit(&target, &samples, 0).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn win32_kill_on_close_job_initializes_cleanly() {
        assert!(!win_job::get_or_create_job().is_null());
    }
}
