use crate::com::ComGuard;
use crate::soundboard::decode_audio_to_48k_mono;
use parking_lot::Mutex;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TARGET_SR: u32 = 48_000;
const BLOCK_FRAMES: usize = 480;
const WAVEFORM_BINS: usize = 512;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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

/// Downloads portable `yt-dlp.exe` and `ffmpeg.exe` into `%LOCALAPPDATA%\JIMPEE\tools\` (no admin needed).
pub fn install_studio_tools<F>(mut on_status: F) -> Result<StudioToolsStatus, String>
where
    F: FnMut(String),
{
    let tools_dir = studio_tools_dir();
    fs::create_dir_all(&tools_dir).map_err(|e| format!("Failed to create tools dir: {e}"))?;

    let status = check_studio_tools();
    if status.ready() {
        return Ok(status);
    }

    on_status("Downloading portable yt-dlp & FFmpeg (no admin needed)...".into());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let ps_script = format!(
            r#"$ErrorActionPreference='Stop'; $ProgressPreference='SilentlyContinue';
$d = '{}'; New-Item -ItemType Directory -Force -Path $d | Out-Null;
$yt = Join-Path $d 'yt-dlp.exe';
if (-not (Test-Path $yt)) {{
  & curl.exe -sSL --fail 'https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe' -o $yt;
  if ($LASTEXITCODE -ne 0) {{ throw 'yt-dlp download failed' }}
}}
$ff = Join-Path $d 'ffmpeg.exe';
if (-not (Test-Path $ff)) {{
  $z = Join-Path $env:TEMP 'jimpee_ff.zip'; $e = Join-Path $env:TEMP 'jimpee_ff_ext';
  & curl.exe -sSL --fail 'https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip' -o $z;
  if ($LASTEXITCODE -ne 0) {{ throw 'FFmpeg download failed' }}
  Remove-Item $e -Recurse -Force -ErrorAction SilentlyContinue;
  New-Item -ItemType Directory -Force -Path $e | Out-Null;
  & tar.exe -xf $z -C $e;
  if ($LASTEXITCODE -ne 0) {{ Expand-Archive -Path $z -DestinationPath $e -Force }}
  $b = Get-ChildItem $e -Recurse -Filter 'ffmpeg.exe' | Select-Object -First 1;
  if ($b) {{ Copy-Item $b.FullName $ff -Force }}
  $p = Get-ChildItem $e -Recurse -Filter 'ffprobe.exe' | Select-Object -First 1;
  if ($p) {{ Copy-Item $p.FullName (Join-Path $d 'ffprobe.exe') -Force }}
  Remove-Item $z -Force -ErrorAction SilentlyContinue;
  Remove-Item $e -Recurse -Force -ErrorAction SilentlyContinue;
}}"#,
            tools_dir.to_string_lossy().replace('\'', "''")
        );

        let out = Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps_script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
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
            max_v = max_v.max(samples[idx].abs());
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

    let tmp_wav = studio_cache_dir().join(format!(
        "extract_{}.wav",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));

    let mut cmd = Command::new(&ffmpeg);
    cmd.args([
        "-y",
        "-i",
        source_path,
        "-vn",
        "-ac",
        "1",
        "-ar",
        "48000",
        "-c:a",
        "pcm_s16le",
        &tmp_wav.to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = cmd
        .output()
        .map_err(|e| format!("Failed to run FFmpeg: {e}"))?;
    if !out.status.success() {
        let _ = fs::remove_file(&tmp_wav);
        return Err(format!(
            "FFmpeg audio extraction failed: {}",
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .last()
                .unwrap_or("unknown error")
        ));
    }

    let res = decode_audio_to_48k_mono(&tmp_wav.to_string_lossy());
    let _ = fs::remove_file(&tmp_wav);
    res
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
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let prefix = format!("yt_{stamp}_");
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
        cmd.args(["--js-runtimes", &format!("deno:{}", deno_path.to_string_lossy())]);
    } else if let Some(node_path) = find_tool("node.exe") {
        cmd.args(["--js-runtimes", &format!("node:{}", node_path.to_string_lossy())]);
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
    cmd.arg(trimmed);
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

    let output = child
        .wait_with_output()
        .map_err(|e| format!("yt-dlp wait failed: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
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
    on_progress(1.0, format!("Ready: {}", media.title));
    Ok(media)
}

fn parse_ytdlp_percent(line: &str) -> Option<f32> {
    let pct_idx = line.find('%')?;
    let prefix = &line[..pct_idx];
    let num_str = prefix.split_whitespace().last()?;
    num_str.parse::<f32>().ok()
}

/// Renders the exact trimmed/processed 48 kHz mono `f32` PCM buffer with speed, gain, normalize, and fades.
pub fn render_edited_audio(samples: &[f32], params: &StudioEditParams) -> Result<Vec<f32>, String> {
    if samples.is_empty() {
        return Err("No audio loaded.".into());
    }
    let total_sec = samples.len() as f32 / TARGET_SR as f32;
    let s0 = params.start_sec.clamp(0.0, total_sec);
    let s1 = params.end_sec.clamp(s0 + 0.05, total_sec);

    let i0 = ((s0 * TARGET_SR as f32).round() as usize).min(samples.len());
    let i1 = ((s1 * TARGET_SR as f32).round() as usize).min(samples.len());
    if i1 <= i0 {
        return Err("Selected clip duration is empty.".into());
    }
    let slice = &samples[i0..i1];

    // Apply speed resampling (0.5x .. 2.0x)
    let speed = params.speed.clamp(0.5, 2.0) as f64;
    let out_len = ((slice.len() as f64) / speed).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    let max_idx = slice.len() - 1;
    for i in 0..out_len {
        let pos = i as f64 * speed;
        let idx = (pos as usize).min(max_idx);
        let next = (idx + 1).min(max_idx);
        let frac = (pos - idx as f64) as f32;
        out.push(slice[idx] * (1.0 - frac) + slice[next] * frac);
    }

    // Optional Auto-Normalize to -1.0 dBFS peak (0.891) before user gain
    let mut total_gain = 10.0_f32.powf(params.gain_db.clamp(-18.0, 18.0) / 20.0);
    if params.normalize {
        let peak = out.iter().fold(0.0_f32, |acc, &x| acc.max(x.abs()));
        if peak > 1e-4 {
            total_gain *= 0.891 / peak;
        }
    }
    for s in &mut out {
        *s = (*s * total_gain).clamp(-0.99, 0.99);
    }

    // Apply smooth linear Fade In & Fade Out
    let fi = ((params.fade_in_ms.max(0.0) / 1000.0) * TARGET_SR as f32) as usize;
    let fi = fi.min(out.len());
    for (i, s) in out[..fi].iter_mut().enumerate() {
        *s *= i as f32 / fi.max(1) as f32;
    }

    let fo = ((params.fade_out_ms.max(0.0) / 1000.0) * TARGET_SR as f32) as usize;
    let fo = fo.min(out.len());
    let fo_start = out.len() - fo;
    for (i, s) in out[fo_start..].iter_mut().enumerate() {
        *s *= 1.0 - (i as f32 / fo.max(1) as f32);
    }

    Ok(out)
}

fn sanitize_filename(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == ' ' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = out.trim().to_string();
    if trimmed.is_empty() {
        out = "jimpee_clip".into();
    } else {
        out = trimmed.chars().take(60).collect();
    }
    out
}

/// Writes a standard 16-bit PCM mono 48 kHz WAV file with zero external dependencies.
pub fn write_wav_16bit(path: &Path, samples: &[f32], sample_rate: u32) -> Result<(), String> {
    let mut f = File::create(path).map_err(|e| format!("Failed to create WAV: {e}"))?;
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36 + data_bytes;
    let byte_rate = sample_rate * 2;

    let mut hdr = Vec::with_capacity(44);
    hdr.extend_from_slice(b"RIFF");
    hdr.extend_from_slice(&riff_size.to_le_bytes());
    hdr.extend_from_slice(b"WAVE");
    hdr.extend_from_slice(b"fmt ");
    hdr.extend_from_slice(&16u32.to_le_bytes());
    hdr.extend_from_slice(&1u16.to_le_bytes()); // PCM
    hdr.extend_from_slice(&1u16.to_le_bytes()); // Mono
    hdr.extend_from_slice(&sample_rate.to_le_bytes());
    hdr.extend_from_slice(&byte_rate.to_le_bytes());
    hdr.extend_from_slice(&2u16.to_le_bytes()); // block align
    hdr.extend_from_slice(&16u16.to_le_bytes()); // bits/sample
    hdr.extend_from_slice(b"data");
    hdr.extend_from_slice(&data_bytes.to_le_bytes());

    f.write_all(&hdr).map_err(|e| e.to_string())?;
    let mut pcm = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        pcm.extend_from_slice(&v.to_le_bytes());
    }
    f.write_all(&pcm).map_err(|e| e.to_string())?;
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
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() % 100_000)
        .unwrap_or(0);
    let out_path = soundboard_clips_dir().join(format!("{safe}_{stamp}.wav"));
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
    let tmp_wav = studio_cache_dir().join(format!("exp_{safe}.wav"));
    write_wav_16bit(&tmp_wav, &rendered, TARGET_SR)?;

    let out_mp3 = exported_media_dir(false).join(format!("{safe}.mp3"));
    let mut cmd = Command::new(&ffmpeg);
    cmd.args([
        "-y",
        "-i",
        &tmp_wav.to_string_lossy(),
        "-b:a",
        "192k",
        &out_mp3.to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().map_err(|e| format!("FFmpeg failed: {e}"))?;
    let _ = fs::remove_file(&tmp_wav);

    if !out.status.success() {
        return Err("FFmpeg MP3 export failed.".into());
    }
    Ok(out_mp3.to_string_lossy().to_string())
}

/// Exports a trimmed `.mp4` video clip (with exact audio polish applied!) into `%USERPROFILE%\Videos\JIMPEE Clips\`.
pub fn export_trimmed_video(
    media: &LoadedStudioMedia,
    params: &StudioEditParams,
    clip_name: &str,
) -> Result<String, String> {
    if !media.has_video {
        return Err("Current media is audio-only. Re-download with 'Video + Audio' enabled to export MP4.".into());
    }
    let tools = check_studio_tools();
    let ffmpeg = tools
        .ffmpeg_path
        .ok_or_else(|| "FFmpeg required for video export.".to_string())?;

    let rendered_audio = render_edited_audio(&media.samples_48k, params)?;
    let safe = sanitize_filename(clip_name);
    let tmp_wav = studio_cache_dir().join(format!("vid_aud_{safe}.wav"));
    write_wav_16bit(&tmp_wav, &rendered_audio, TARGET_SR)?;

    let dur = (params.end_sec - params.start_sec).max(0.05);
    let speed = params.speed.clamp(0.5, 2.0);
    let out_mp4 = exported_media_dir(true).join(format!("{safe}.mp4"));

    let mut cmd = Command::new(&ffmpeg);
    cmd.args([
        "-y",
        "-ss",
        &format!("{:.3}", params.start_sec.max(0.0)),
        "-t",
        &format!("{:.3}", dur),
        "-i",
        &media.source_path,
        "-i",
        &tmp_wav.to_string_lossy(),
        "-map",
        "0:v:0",
        "-map",
        "1:a:0",
    ]);
    if (speed - 1.0).abs() > 0.01 {
        cmd.args(["-vf", &format!("setpts=PTS/{:.4}", speed)]);
    }
    cmd.args([
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "20",
        "-c:a",
        "aac",
        "-b:a",
        "192k",
        "-shortest",
        &out_mp4.to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = cmd.output().map_err(|e| format!("FFmpeg video export failed: {e}"))?;
    let _ = fs::remove_file(&tmp_wav);

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "Video export failed: {}",
            stderr.lines().last().unwrap_or("unknown error")
        ));
    }
    Ok(out_mp4.to_string_lossy().to_string())
}

// ============================================================================
// Real-Time Studio Selection Preview Player (0% idle CPU, live playhead)
// ============================================================================

struct PreviewShared {
    playing: bool,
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
            let mut sh = self.shared.lock();
            sh.samples = rendered;
            sh.cursor = 0;
            sh.start_sec = params.start_sec;
            sh.speed = params.speed.clamp(0.5, 2.0);
            sh.loop_preview = params.loop_preview;
            sh.device_id = monitor_device_id;
            sh.playing = true;
        }
    }

    pub fn stop(&self) {
        let mut sh = self.shared.lock();
        sh.playing = false;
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
        self.shared.lock().playing = false;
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
                    400_000,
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

    fn write_mono(&self, mono: &[f32]) {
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
                    let v = s.clamp(-1.0, 1.0);
                    dst[i * 2] = v;
                    dst[i * 2 + 1] = v;
                }
                let _ = self.render.ReleaseBuffer(n as u32, 0);
            }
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

        // Catch up up to 4 blocks (40 ms) to stay locked at exact 48 kHz despite Windows 15.6 ms timer ticks
        let mut produced_any = false;
        let mut cursor_tick = target_tick;
        for _ in 0..4 {
            if cursor_tick > now {
                break;
            }
            let (playing, n_read, dev_id) = {
                let mut sh = shared.lock();
                if !sh.playing || sh.samples.is_empty() {
                    (false, 0usize, sh.device_id.clone())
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
                    (true, BLOCK_FRAMES, sh.device_id.clone())
                }
            };

            if !playing {
                break;
            }
            produced_any = true;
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
                if let Some(o) = &out {
                    o.write_mono(&block[..n_read]);
                }
            }
            #[cfg(not(windows))]
            let _ = (n_read, dev_id);
        }

        if !produced_any {
            next_tick = None;
            #[cfg(windows)]
            {
                out = None;
            }
            thread::sleep(Duration::from_millis(20));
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
    live_peak: f32,
    error: Option<String>,
}

/// Captures live desktop/browser audio (YouTube, TikTok, Twitch, games) straight into Clip Studio
/// via Windows WASAPI Render Loopback — zero cookies, zero external tools, instant waveform!
pub struct StudioLoopbackRecorder {
    shared: Arc<Mutex<LoopbackRecShared>>,
    stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StudioLoopbackRecorder {
    pub fn start(device_id: Option<String>) -> Self {
        let shared = Arc::new(Mutex::new(LoopbackRecShared {
            samples: Vec::with_capacity(TARGET_SR as usize * 15),
            started_at: Instant::now(),
            live_peak: 0.0,
            error: None,
        }));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let sh = shared.clone();
        let st = stop_flag.clone();

        let handle = thread::Builder::new()
            .name("jimpee-studio-loopback".into())
            .spawn(move || run_studio_loopback_capture(device_id, sh, st))
            .ok();

        Self {
            shared,
            stop_flag,
            handle,
        }
    }

    pub fn state(&self) -> StudioRecordState {
        let sh = self.shared.lock();
        StudioRecordState {
            is_recording: !self.stop_flag.load(Ordering::Relaxed),
            elapsed_sec: sh.started_at.elapsed().as_secs_f32(),
            live_peak: sh.live_peak,
        }
    }

    pub fn stop_and_build_media(mut self) -> Result<LoadedStudioMedia, String> {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let mut sh = self.shared.lock();
        if let Some(err) = sh.error.take() {
            return Err(err);
        }
        let samples = std::mem::take(&mut sh.samples);
        drop(sh);

        if samples.len() < (TARGET_SR as usize / 10) {
            return Err(
                "No PC audio captured yet — play your YouTube/TikTok audio in Chrome while recording, then click Stop."
                    .into(),
            );
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() % 100_000)
            .unwrap_or(0);
        let out_wav = studio_cache_dir().join(format!("pc_capture_{stamp}.wav"));
        write_wav_16bit(&out_wav, &samples, TARGET_SR)?;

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

fn run_studio_loopback_capture(
    device_id: Option<String>,
    shared: Arc<Mutex<LoopbackRecShared>>,
    stop: Arc<AtomicBool>,
) {
    #[cfg(not(windows))]
    {
        let _ = (device_id, shared, stop);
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

        unsafe {
            let enumerator: IMMDeviceEnumerator =
                match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                    Ok(e) => e,
                    Err(e) => {
                        shared.lock().error = Some(format!("WASAPI init failed: {e}"));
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
                    return;
                }
            };
            let client: IAudioClient = match device.Activate(CLSCTX_ALL, None) {
                Ok(c) => c,
                Err(e) => {
                    shared.lock().error = Some(format!("WASAPI activate failed: {e}"));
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
                return;
            }
            let capture: IAudioCaptureClient = match client.GetService() {
                Ok(c) => c,
                Err(e) => {
                    shared.lock().error = Some(format!("WASAPI capture service failed: {e}"));
                    return;
                }
            };
            if let Err(e) = client.Start() {
                shared.lock().error = Some(format!("WASAPI start failed: {e}"));
                return;
            }

            let mut local_chunk: Vec<f32> = Vec::with_capacity(2048);
            while !stop.load(Ordering::Relaxed) {
                local_chunk.clear();
                let mut chunk_peak = 0.0_f32;
                loop {
                    let pkt = match capture.GetNextPacketSize() {
                        Ok(n) if n > 0 => n,
                        _ => break,
                    };
                    let mut ptr = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    if capture
                        .GetBuffer(&mut ptr, &mut frames, &mut flags, None, None)
                        .is_err()
                    {
                        break;
                    }
                    let n_frames = frames as usize;
                    if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || ptr.is_null() {
                        local_chunk.resize(local_chunk.len() + n_frames, 0.0);
                    } else {
                        let slice = std::slice::from_raw_parts(ptr as *const f32, n_frames * 2);
                        for lr in slice.chunks_exact(2) {
                            let m = ((lr[0] + lr[1]) * 0.5).clamp(-1.0, 1.0);
                            chunk_peak = chunk_peak.max(m.abs());
                            local_chunk.push(m);
                        }
                    }
                    let _ = capture.ReleaseBuffer(frames);
                    if pkt == 0 {
                        break;
                    }
                }

                {
                    let mut sh = shared.lock();
                    if !local_chunk.is_empty() {
                        let rem = MAX_SAMPLES.saturating_sub(sh.samples.len());
                        if rem > 0 {
                            let take = local_chunk.len().min(rem);
                            sh.samples.extend_from_slice(&local_chunk[..take]);
                        }
                        sh.live_peak = chunk_peak;
                    } else {
                        // Pad silence while PC is quiet so timeline reflects real elapsed time
                        if !sh.samples.is_empty() && sh.samples.len() + 480 <= MAX_SAMPLES {
                            let new_len = sh.samples.len() + 480;
                            sh.samples.resize(new_len, 0.0);
                        }
                        sh.live_peak *= 0.7;
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            let _ = client.Stop();
        }
    }
}
