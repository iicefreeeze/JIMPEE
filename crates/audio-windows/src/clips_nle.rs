//! Non-linear clip editing (NLE) sidecar metadata, track probing, preview audio, and export engine.

use crate::clips::{
    clips_output_dir, clips_thumbs_dir, compute_discord_bitrate_plan, detected_gpu_adapter_name,
    ensure_clip_thumbnail, parse_ffmpeg_duration_stderr, DiscordTier, SavedClipInfo,
};
use crate::studio::{
    check_studio_tools, find_ffprobe_path, next_unique_id, run_cmd_output_in_job, TempFileGuard,
};
use audio_core::{ClipAspectMode, ClipBookmark, ClipNleProject, ClipSegment};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const PREVIEW_AUDIO_SR: f32 = 48_000.0;

/// Serializes sidecar file writes so concurrent saves never corrupt JSON.
static SIDECAR_IO_LOCK: Mutex<()> = Mutex::new(());

/// Cache of probed NLE video encoder selections keyed by `"{video_codec}|{encoder_pref}"`.
static NLE_ENCODER_CACHE: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClipSidecarMeta {
    pub game_name: String,
    pub has_separate_tracks: bool,
    pub bookmarks: Vec<ClipBookmark>,
    pub project: Option<ClipNleProject>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClipTrackInfo {
    pub audio_stream_count: u32,
    pub has_separate_tracks: bool,
    pub duration_sec: f32,
    pub width: u32,
    pub height: u32,
}

fn clamp_finite(v: f32, min: f32, max: f32, default: f32) -> f32 {
    if v.is_finite() {
        v.clamp(min, max)
    } else {
        default
    }
}

// ============================================================================
// 1. Sidecar Metadata Persistence
// ============================================================================

fn projects_sidecar_dir() -> PathBuf {
    clips_thumbs_dir().join("projects")
}

/// Normalizes a clip path for deterministic hashing across relative/extended/mixed-case variants.
fn canonical_path_key(clip_path: &str) -> String {
    let raw = fs::canonicalize(clip_path)
        .unwrap_or_else(|_| PathBuf::from(clip_path))
        .to_string_lossy()
        .to_string();
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(ext) = raw.strip_prefix(r"\\?\") {
        ext.to_string()
    } else {
        raw
    };
    #[cfg(windows)]
    {
        stripped.replace('/', "\\").to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        stripped
    }
}

/// Deterministic 128-bit FNV-1a hex hash of the canonical clip path.
fn hash_clip_path(clip_path: &str) -> String {
    let key = canonical_path_key(clip_path);
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET_BASIS;
    for &b in key.as_bytes() {
        hash ^= b as u128;
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:032x}")
}

fn sidecar_path_in_dir(projects_dir: &Path, clip_path: &str) -> PathBuf {
    projects_dir.join(format!("{}.json", hash_clip_path(clip_path)))
}

fn legacy_sidecar_paths(clip_path: &str) -> [PathBuf; 2] {
    let appended = PathBuf::from(format!("{clip_path}.jimpee.json"));
    let swapped = Path::new(clip_path).with_extension("jimpee.json");
    [appended, swapped]
}

fn load_clip_sidecar_in_dir(projects_dir: &Path, clip_path: &str) -> ClipSidecarMeta {
    if clip_path.trim().is_empty() {
        return ClipSidecarMeta::default();
    }
    let _guard = SIDECAR_IO_LOCK.lock();
    let primary = sidecar_path_in_dir(projects_dir, clip_path);
    if let Ok(raw) = fs::read_to_string(&primary) {
        if let Ok(meta) = serde_json::from_str::<ClipSidecarMeta>(&raw) {
            return meta;
        }
    }
    for legacy in legacy_sidecar_paths(clip_path) {
        if let Ok(raw) = fs::read_to_string(&legacy) {
            if let Ok(meta) = serde_json::from_str::<ClipSidecarMeta>(&raw) {
                return meta;
            }
        }
    }
    ClipSidecarMeta::default()
}

fn save_clip_sidecar_in_dir(
    projects_dir: &Path,
    clip_path: &str,
    meta: &ClipSidecarMeta,
) -> Result<(), String> {
    if clip_path.trim().is_empty() {
        return Err("Clip path cannot be empty.".into());
    }
    let _guard = SIDECAR_IO_LOCK.lock();
    fs::create_dir_all(projects_dir)
        .map_err(|e| format!("Failed to create sidecar directory: {e}"))?;
    let json = serde_json::to_string_pretty(meta)
        .map_err(|e| format!("Failed to serialize sidecar JSON: {e}"))?;
    let final_path = sidecar_path_in_dir(projects_dir, clip_path);
    let tmp_path = projects_dir.join(format!(
        ".{}.{}.tmp",
        hash_clip_path(clip_path),
        next_unique_id()
    ));
    let mut tmp_guard = TempFileGuard::new(tmp_path);
    fs::write(tmp_guard.path(), json)
        .map_err(|e| format!("Failed to write temporary sidecar file: {e}"))?;
    fs::rename(tmp_guard.path(), &final_path)
        .map_err(|e| format!("Failed to atomically commit sidecar file: {e}"))?;
    tmp_guard.disarm();
    Ok(())
}

/// Loads clip sidecar metadata from `%LOCALAPPDATA%\JIMPEE\clips_thumbs\projects\<hash>.json`,
/// gracefully falling back to a legacy `<clip>.jimpee.json` next to the clip if present.
pub fn load_clip_sidecar(clip_path: &str) -> ClipSidecarMeta {
    load_clip_sidecar_in_dir(&projects_sidecar_dir(), clip_path)
}

/// Atomically persists clip sidecar metadata inside `%LOCALAPPDATA%\JIMPEE\clips_thumbs\projects\<hash>.json`.
pub fn save_clip_sidecar(clip_path: &str, meta: &ClipSidecarMeta) -> Result<(), String> {
    save_clip_sidecar_in_dir(&projects_sidecar_dir(), clip_path, meta)
}

// ============================================================================
// 2. Multi-Track Video / Audio Probing
// ============================================================================

#[derive(Debug, Deserialize)]
struct FfprobeOutput {
    #[serde(default)]
    streams: Vec<FfprobeStream>,
    #[serde(default)]
    format: FfprobeFormat,
}

#[derive(Debug, Deserialize, Default)]
struct FfprobeStream {
    #[serde(default)]
    codec_type: String,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
struct FfprobeFormat {
    #[serde(default)]
    duration: Option<String>,
}

pub(crate) fn parse_ffprobe_tracks_json(raw: &str) -> Option<ClipTrackInfo> {
    let parsed: FfprobeOutput = serde_json::from_str(raw).ok()?;
    let mut audio_stream_count = 0u32;
    let mut width = 0u32;
    let mut height = 0u32;

    for stream in &parsed.streams {
        match stream.codec_type.as_str() {
            "audio" => audio_stream_count = audio_stream_count.saturating_add(1),
            "video" if width == 0 && height == 0 => {
                if let (Some(w), Some(h)) = (stream.width, stream.height) {
                    if w > 0 && h > 0 {
                        width = w;
                        height = h;
                    }
                }
            }
            _ => {}
        }
    }

    let duration_sec = parsed
        .format
        .duration
        .as_deref()
        .and_then(|d| d.trim().parse::<f32>().ok())
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(0.0);

    Some(ClipTrackInfo {
        audio_stream_count,
        has_separate_tracks: audio_stream_count >= 3,
        duration_sec,
        width,
        height,
    })
}

fn parse_dimensions_from_video_stream_line(line: &str) -> Option<(u32, u32)> {
    // Example line:
    // "  Stream #0:0[0x1](und): Video: h264 (High) (avc1 / 0x31637661), yuv420p(tv, bt709), 1920x1080 [SAR 1:1 DAR 16:9], 10000 kb/s, 60 fps"
    let after_video = line.split_once("Video:")?.1;
    for part in after_video.split([',', ' ', '\t', '(', ')', '[', ']']) {
        let token = part.trim();
        if let Some((w_s, h_s)) = token.split_once('x') {
            if !w_s.is_empty()
                && !h_s.is_empty()
                && w_s.bytes().all(|b| b.is_ascii_digit())
                && h_s.bytes().all(|b| b.is_ascii_digit())
            {
                if let (Ok(w), Ok(h)) = (w_s.parse::<u32>(), h_s.parse::<u32>()) {
                    if (16..=16_384).contains(&w) && (16..=16_384).contains(&h) {
                        return Some((w, h));
                    }
                }
            }
        }
    }
    None
}

pub(crate) fn parse_ffmpeg_probe_stderr(stderr: &str) -> ClipTrackInfo {
    let mut audio_stream_count = 0u32;
    let mut width = 0u32;
    let mut height = 0u32;

    for line in stderr.lines() {
        if !line.contains("Stream #0:") {
            continue;
        }
        if line.contains(": Audio:") {
            audio_stream_count = audio_stream_count.saturating_add(1);
        } else if line.contains(": Video:") && width == 0 && height == 0 {
            if let Some((w, h)) = parse_dimensions_from_video_stream_line(line) {
                width = w;
                height = h;
            }
        }
    }

    let duration_sec = parse_ffmpeg_duration_stderr(stderr).unwrap_or(0.0);
    ClipTrackInfo {
        audio_stream_count,
        has_separate_tracks: audio_stream_count >= 3,
        duration_sec,
        width,
        height,
    }
}

/// Probes video dimensions, duration, and audio track count (`has_separate_tracks = audio_stream_count >= 3`).
/// Uses `ffprobe` JSON first with an automatic `ffmpeg -i` stderr fallback if `ffprobe` is missing.
pub fn probe_clip_tracks(clip_path: &str) -> ClipTrackInfo {
    let path = Path::new(clip_path);
    if !path.exists() {
        return ClipTrackInfo::default();
    }

    if let Some(ffprobe) = find_ffprobe_path() {
        let mut cmd = Command::new(&ffprobe);
        cmd.args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,width,height",
            "-show_entries",
            "format=duration",
            "-of",
            "json",
            clip_path,
        ]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(out) = run_cmd_output_in_job(&mut cmd) {
            if out.status.success() {
                let stdout = String::from_utf8_lossy(&out.stdout);
                if let Some(info) = parse_ffprobe_tracks_json(&stdout) {
                    if info.duration_sec > 0.0 || info.width > 0 || info.audio_stream_count > 0 {
                        return info;
                    }
                }
            }
        }
    }

    let Some(ffmpeg) = check_studio_tools().ffmpeg_path else {
        return ClipTrackInfo::default();
    };
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-hide_banner", "-i", clip_path]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if let Ok(out) = run_cmd_output_in_job(&mut cmd) {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return parse_ffmpeg_probe_stderr(&stderr);
    }

    ClipTrackInfo::default()
}

// ============================================================================
// 3. Live NLE Preview Audio Renderer
// ============================================================================

/// Smooth C1-continuous `tanh` soft-limiter above 0.9 so 200% track boosts never harsh-clip.
pub(crate) fn soft_limit_sample(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    let ax = x.abs();
    if ax <= 0.9 {
        x
    } else {
        let excess = (ax - 0.9) / 0.1;
        x.signum() * (0.9 + 0.1 * excess.tanh())
    }
}

fn decode_audio_stream_48k_mono(
    ffmpeg: &Path,
    clip_path: &str,
    map_spec: &str,
) -> Result<Vec<f32>, String> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-threads",
        "2",
        "-i",
        clip_path,
        "-vn",
        "-map",
        map_spec,
        "-ac",
        "1",
        "-ar",
        "48000",
        "-f",
        "f32le",
        "pipe:1",
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = run_cmd_output_in_job(&mut cmd)
        .map_err(|e| format!("Failed to launch FFmpeg preview audio decode: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("FFmpeg failed to decode audio stream {map_spec}.")
        } else {
            err
        });
    }
    let (chunks, _) = out.stdout.as_chunks::<4>();
    let mut samples = Vec::with_capacity(chunks.len());
    for &chunk in chunks {
        let val = f32::from_le_bytes(chunk);
        samples.push(if val.is_finite() { val } else { 0.0 });
    }
    Ok(samples)
}

/// Pure mixer for source-aligned 48 kHz mono preview audio:
/// mixes optional separate Game + Mic tracks with smooth `tanh` soft-limiting and applies
/// audio fade-in / fade-out envelopes across the first / last kept segment boundaries.
pub(crate) fn mix_preview_audio_pcm(
    game_pcm: &[f32],
    mic_pcm: Option<&[f32]>,
    project: &ClipNleProject,
) -> (Vec<f32>, f32) {
    let mix = &project.audio_mix;
    let game_gain = if mix.mute_game {
        0.0
    } else {
        clamp_finite(mix.game_volume, 0.0, 2.0, 1.0)
    };
    let mic_gain = if mix.mute_mic {
        0.0
    } else {
        clamp_finite(mix.mic_volume, 0.0, 2.0, 1.0)
    };

    let total_len = match mic_pcm {
        Some(mic) => game_pcm.len().max(mic.len()),
        None => game_pcm.len(),
    };
    let mut out = Vec::with_capacity(total_len);
    match mic_pcm {
        Some(mic) => {
            for i in 0..total_len {
                let g = game_pcm.get(i).copied().unwrap_or(0.0);
                let m = mic.get(i).copied().unwrap_or(0.0);
                out.push(soft_limit_sample(g * game_gain + m * mic_gain));
            }
        }
        None => {
            for &g in game_pcm {
                out.push(soft_limit_sample(g * game_gain));
            }
        }
    }

    let duration_sec = total_len as f32 / PREVIEW_AUDIO_SR;
    if total_len == 0 {
        return (out, 0.0);
    }

    let mut fade_in = clamp_finite(mix.fade_in_sec, 0.0, 5.0, 0.0);
    let mut fade_out = clamp_finite(mix.fade_out_sec, 0.0, 5.0, 0.0);
    if fade_in <= 0.001 && fade_out <= 0.001 {
        return (out, duration_sec);
    }

    let mut sanitized = project.clone();
    sanitized.sanitize(duration_sec);
    let kept = sanitized.kept_segments();
    let (first_seg, last_seg) = match (kept.first(), kept.last()) {
        (Some(f), Some(l)) => ((*f).clone(), (*l).clone()),
        _ => {
            let full = ClipSegment {
                start_sec: 0.0,
                end_sec: duration_sec,
                speed: 1.0,
                enabled: true,
            };
            (full.clone(), full)
        }
    };

    let out_dur = sanitized.output_duration_sec().max(0.05);
    if fade_in + fade_out > out_dur {
        let scale = (out_dur / (fade_in + fade_out)).min(1.0);
        fade_in *= scale;
        fade_out *= scale;
    }

    // Map output-timeline fade durations onto the first/last kept segments' source timestamps.
    let first_span = (first_seg.end_sec - first_seg.start_sec).max(0.0);
    let first_speed = clamp_finite(first_seg.speed, 0.25, 4.0, 1.0);
    let fi_src = (fade_in * first_speed).min(first_span);
    if fi_src > 0.001 {
        let start_idx = ((first_seg.start_sec * PREVIEW_AUDIO_SR).round() as usize).min(total_len);
        let fade_samples = ((fi_src * PREVIEW_AUDIO_SR).round() as usize).max(1);
        let end_idx = start_idx.saturating_add(fade_samples).min(total_len);
        let denom = fade_samples as f32;
        for (offset, sample) in out[start_idx..end_idx].iter_mut().enumerate() {
            *sample *= (offset as f32 / denom).clamp(0.0, 1.0);
        }
    }

    let last_span = (last_seg.end_sec - last_seg.start_sec).max(0.0);
    let last_speed = clamp_finite(last_seg.speed, 0.25, 4.0, 1.0);
    let fo_src = (fade_out * last_speed).min(last_span);
    if fo_src > 0.001 {
        let end_idx = ((last_seg.end_sec * PREVIEW_AUDIO_SR).round() as usize).min(total_len);
        let fade_samples = ((fo_src * PREVIEW_AUDIO_SR).round() as usize).max(1);
        let start_idx = end_idx.saturating_sub(fade_samples);
        let denom = fade_samples as f32;
        for (offset, sample) in out[start_idx..end_idx].iter_mut().enumerate() {
            let rem = fade_samples.saturating_sub(offset + 1);
            *sample *= (rem as f32 / denom).clamp(0.0, 1.0);
        }
    }

    (out, duration_sec)
}

/// Renders source-aligned 48 kHz mono `f32` preview PCM for the Clip Editor so scrubbing and
/// real-time cut-skipping reflect live Game/Mic track volumes, mutes, soft-limiting, and fades.
pub fn render_nle_preview_audio(
    clip_path: &str,
    project: &ClipNleProject,
    has_separate_tracks: bool,
) -> Result<(Vec<f32>, f32), String> {
    if !Path::new(clip_path).exists() {
        return Err("Clip file not found.".into());
    }
    let ffmpeg = check_studio_tools()
        .ffmpeg_path
        .ok_or_else(|| "FFmpeg not installed yet.".to_string())?;

    if has_separate_tracks {
        match (
            decode_audio_stream_48k_mono(&ffmpeg, clip_path, "0:a:1"),
            decode_audio_stream_48k_mono(&ffmpeg, clip_path, "0:a:2"),
        ) {
            (Ok(game_pcm), Ok(mic_pcm)) => {
                return Ok(mix_preview_audio_pcm(&game_pcm, Some(&mic_pcm), project));
            }
            _ => {
                // Fall back gracefully to primary mix track `0:a:0` if either map is absent.
            }
        }
    }

    let mix_pcm = decode_audio_stream_48k_mono(&ffmpeg, clip_path, "0:a:0")?;
    Ok(mix_preview_audio_pcm(&mix_pcm, None, project))
}

// ============================================================================
// 4. Multi-Segment NLE FFmpeg Filtergraph, Codec Args & Export Engine
// ============================================================================

fn format_atempo_factor(v: f32) -> String {
    if (v - 0.5).abs() < 1e-4 {
        "0.5".into()
    } else if (v - 2.0).abs() < 1e-4 {
        "2.0".into()
    } else {
        let s = format!("{v:.4}");
        let trimmed = s.trim_end_matches('0');
        if trimmed.ends_with('.') {
            format!("{trimmed}0")
        } else {
            trimmed.to_string()
        }
    }
}

/// Builds an exact chained FFmpeg `atempo` filter string for any speed in `0.25..=4.0`.
/// Because each `atempo` instance only accepts `0.5..=2.0`, values outside that range are
/// decomposed into cascaded stages (e.g. `0.25` -> `atempo=0.5,atempo=0.5`, `4.0` -> `atempo=2.0,atempo=2.0`).
pub fn build_atempo_chain(speed: f32) -> String {
    let mut rem = clamp_finite(speed, 0.25, 4.0, 1.0);
    if (rem - 1.0).abs() < 1e-4 {
        return String::new();
    }
    let mut stages = Vec::new();
    while rem > 2.0 + 1e-4 {
        stages.push("atempo=2.0".to_string());
        rem /= 2.0;
    }
    while rem < 0.5 - 1e-4 {
        stages.push("atempo=0.5".to_string());
        rem /= 0.5;
    }
    if (rem - 1.0).abs() > 1e-4 || stages.is_empty() {
        stages.push(format!("atempo={}", format_atempo_factor(rem)));
    }
    stages.join(",")
}

fn vertical_target_dimensions(target_height: Option<u32>) -> (u32, u32) {
    match target_height {
        None => (1080, 1920),
        Some(h) if h >= 1080 => (1080, 1920),
        Some(h) if h >= 720 => (720, 1280),
        Some(h) if h >= 480 => (540, 960),
        Some(_) => (360, 640),
    }
}

fn normalize_zero(v: f32) -> f32 {
    if v.abs() < 1e-6 {
        0.0
    } else {
        v
    }
}

fn clamp_fade_pair(mut fade_in: f32, mut fade_out: f32, out_dur: f32) -> (f32, f32) {
    let dur = if out_dur.is_finite() {
        out_dur.max(0.0)
    } else {
        0.0
    };
    fade_in = clamp_finite(fade_in, 0.0, 5.0, 0.0).min(dur);
    fade_out = clamp_finite(fade_out, 0.0, 5.0, 0.0).min(dur);
    let total = fade_in + fade_out;
    if total > dur && total > 0.0 {
        let scale = dur / total;
        fade_in *= scale;
        fade_out *= scale;
    }
    (fade_in, fade_out)
}

/// Appends aspect-ratio scaling/cropping stages to `chains` and updates `v_cur`.
/// Shared by both audio+video and video-only NLE filtergraphs so dimensions and crop offsets are
/// always even and strictly within `[0, iw]` / `[0, ih]` even when source dimensions are unknown.
fn append_aspect_filter(
    chains: &mut Vec<String>,
    v_cur: &mut String,
    project: &ClipNleProject,
    target_height: Option<u32>,
    src_w: u32,
    src_h: u32,
) {
    match project.aspect_mode {
        ClipAspectMode::Original => {
            if let Some(h) = target_height {
                let h_even = (h & !1).max(2);
                chains.push(format!(
                    "{v_cur}scale=-2:'max(2,trunc(min({h_even},ih)/2)*2)':flags=lanczos[vasp]"
                ));
                *v_cur = "[vasp]".to_string();
            }
        }
        ClipAspectMode::Vertical9x16Blur => {
            let (tw, th) = vertical_target_dimensions(target_height);
            let fg_scale = if src_w > 0 && src_h > src_w {
                format!(
                    "scale={tw}:{th}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=lanczos"
                )
            } else {
                format!("scale={tw}:-2:flags=lanczos")
            };
            chains.push(format!("{v_cur}split=2[vbg_in][vfg_in]"));
            chains.push(format!(
                "[vbg_in]scale={tw}:{th}:force_original_aspect_ratio=increase:flags=fast_bilinear,crop={tw}:{th},boxblur=20:5[vbg]"
            ));
            chains.push(format!("[vfg_in]{fg_scale}[vfg]"));
            chains.push("[vbg][vfg]overlay=(W-w)/2:(H-h)/2[vasp]".to_string());
            *v_cur = "[vasp]".to_string();
        }
        ClipAspectMode::Vertical9x16Crop => {
            let (tw, th) = vertical_target_dimensions(target_height);
            let pan = normalize_zero(clamp_finite(project.crop_x_offset, -1.0, 1.0, 0.0));
            let is_taller_than_9x16 =
                src_w > 0 && src_h > 0 && (src_w as u64) * 16 < (src_h as u64) * 9;
            if is_taller_than_9x16 {
                let crop_w = "max(2,trunc(iw/2)*2)";
                let crop_h = "max(2,trunc(min(ih,iw*16/9)/2)*2)";
                chains.push(format!(
                    "{v_cur}crop='{crop_w}':'{crop_h}':0:'max(0,trunc((ih-{crop_h})*0.5))',scale={tw}:{th}:flags=lanczos[vasp]"
                ));
            } else {
                let crop_w = "max(2,trunc(min(iw,ih*9/16)/2)*2)";
                let crop_h = "max(2,trunc(ih/2)*2)";
                chains.push(format!(
                    "{v_cur}crop='{crop_w}':'{crop_h}':'max(0,trunc((iw-{crop_w})*(0.5+0.5*{pan:.4})))':0,scale={tw}:{th}:flags=lanczos[vasp]"
                ));
            }
            *v_cur = "[vasp]".to_string();
        }
    }
}

/// Builds `(filter_complex, video_out_label, audio_out_label)` for full multi-segment NLE export,
/// supporting per-segment trims & speeds (`0.25x..4.0x`), 3-track Game+Mic vs legacy single-track
/// audio mixing, `Original` / `Vertical9x16Blur` / `Vertical9x16Crop` aspect transforms, video &
/// audio fades, and soft limiting when boosted above 100%.
pub fn build_nle_filter_complex(
    project: &ClipNleProject,
    has_separate_tracks: bool,
    target_height: Option<u32>,
    src_w: u32,
    src_h: u32,
) -> (String, String, String) {
    let kept_refs = project.kept_segments();
    let fallback_seg = ClipSegment {
        start_sec: 0.0,
        end_sec: 0.1,
        speed: 1.0,
        enabled: true,
    };
    let segments: Vec<&ClipSegment> = if kept_refs.is_empty() {
        vec![project.segments.first().unwrap_or(&fallback_seg)]
    } else {
        kept_refs
    };

    let mix = &project.audio_mix;
    let game_vol = if mix.mute_game {
        0.0
    } else {
        clamp_finite(mix.game_volume, 0.0, 2.0, 1.0)
    };
    let mic_vol = if mix.mute_mic {
        0.0
    } else {
        clamp_finite(mix.mic_volume, 0.0, 2.0, 1.0)
    };

    let mut chains: Vec<String> = Vec::new();
    let mut out_dur = 0.0_f32;

    for (i, seg) in segments.iter().enumerate() {
        let s = clamp_finite(seg.start_sec, 0.0, f32::MAX, 0.0);
        let e = clamp_finite(seg.end_sec, s + 0.05, f32::MAX, s + 0.05);
        let speed = clamp_finite(seg.speed, 0.25, 4.0, 1.0);
        out_dur += (e - s) / speed;

        chains.push(format!(
            "[0:v]trim=start={s:.3}:end={e:.3},setpts=(PTS-STARTPTS)/{speed:.4}[v{i}]"
        ));

        let atempo = build_atempo_chain(speed);
        if has_separate_tracks {
            chains.push(format!(
                "[0:a:1]atrim=start={s:.3}:end={e:.3},asetpts=PTS-STARTPTS,volume={game_vol:.3}[ag{i}]"
            ));
            chains.push(format!(
                "[0:a:2]atrim=start={s:.3}:end={e:.3},asetpts=PTS-STARTPTS,volume={mic_vol:.3}[am{i}]"
            ));
            if atempo.is_empty() {
                chains.push(format!(
                    "[ag{i}][am{i}]amix=inputs=2:duration=longest:normalize=0[a{i}]"
                ));
            } else {
                chains.push(format!(
                    "[ag{i}][am{i}]amix=inputs=2:duration=longest:normalize=0,{atempo}[a{i}]"
                ));
            }
        } else if atempo.is_empty() {
            chains.push(format!(
                "[0:a:0]atrim=start={s:.3}:end={e:.3},asetpts=PTS-STARTPTS,volume={game_vol:.3}[a{i}]"
            ));
        } else {
            chains.push(format!(
                "[0:a:0]atrim=start={s:.3}:end={e:.3},asetpts=PTS-STARTPTS,volume={game_vol:.3},{atempo}[a{i}]"
            ));
        }
    }

    let n = segments.len();
    let (mut v_cur, mut a_cur) = if n == 1 {
        ("[v0]".to_string(), "[a0]".to_string())
    } else {
        let mut concat_inputs = String::new();
        for i in 0..n {
            concat_inputs.push_str(&format!("[v{i}][a{i}]"));
        }
        chains.push(format!("{concat_inputs}concat=n={n}:v=1:a=1[vcat][acat]"));
        ("[vcat]".to_string(), "[acat]".to_string())
    };

    // Aspect ratio transform on video
    append_aspect_filter(
        &mut chains,
        &mut v_cur,
        project,
        target_height,
        src_w,
        src_h,
    );

    // Video fades
    let (v_fi, v_fo) = clamp_fade_pair(
        project.video_fade_in_sec,
        project.video_fade_out_sec,
        out_dur,
    );
    let mut v_fades = Vec::new();
    if v_fi > 0.01 {
        v_fades.push(format!("fade=t=in:st=0:d={v_fi:.3}"));
    }
    if v_fo > 0.01 {
        let st = (out_dur - v_fo).max(0.0);
        v_fades.push(format!("fade=t=out:st={st:.3}:d={v_fo:.3}"));
    }
    if !v_fades.is_empty() {
        chains.push(format!("{v_cur}{}[vout]", v_fades.join(",")));
        v_cur = "[vout]".to_string();
    }

    // Audio fades + limiter when boosted > 1.0
    let (a_fi, a_fo) = clamp_fade_pair(mix.fade_in_sec, mix.fade_out_sec, out_dur);
    let mut a_post = Vec::new();
    if a_fi > 0.01 {
        a_post.push(format!("afade=t=in:st=0:d={a_fi:.3}"));
    }
    if a_fo > 0.01 {
        let st = (out_dur - a_fo).max(0.0);
        a_post.push(format!("afade=t=out:st={st:.3}:d={a_fo:.3}"));
    }
    let boosted = game_vol > 1.001
        || (has_separate_tracks && (mic_vol > 1.001 || (game_vol + mic_vol) > 1.001));
    if boosted {
        a_post.push("alimiter=limit=0.95".to_string());
    }
    if !a_post.is_empty() {
        chains.push(format!("{a_cur}{}[aout]", a_post.join(",")));
        a_cur = "[aout]".to_string();
    }

    (chains.join(";"), v_cur, a_cur)
}

/// Video-only filtergraph fallback for silent MP4 clips (`audio_stream_count == 0`).
fn build_nle_video_only_filter_complex(
    project: &ClipNleProject,
    target_height: Option<u32>,
    src_w: u32,
    src_h: u32,
) -> (String, String) {
    let kept_refs = project.kept_segments();
    let fallback_seg = ClipSegment {
        start_sec: 0.0,
        end_sec: 0.1,
        speed: 1.0,
        enabled: true,
    };
    let segments: Vec<&ClipSegment> = if kept_refs.is_empty() {
        vec![project.segments.first().unwrap_or(&fallback_seg)]
    } else {
        kept_refs
    };

    let mut chains = Vec::new();
    let mut out_dur = 0.0_f32;
    for (i, seg) in segments.iter().enumerate() {
        let s = clamp_finite(seg.start_sec, 0.0, f32::MAX, 0.0);
        let e = clamp_finite(seg.end_sec, s + 0.05, f32::MAX, s + 0.05);
        let speed = clamp_finite(seg.speed, 0.25, 4.0, 1.0);
        out_dur += (e - s) / speed;
        chains.push(format!(
            "[0:v]trim=start={s:.3}:end={e:.3},setpts=(PTS-STARTPTS)/{speed:.4}[v{i}]"
        ));
    }

    let n = segments.len();
    let mut v_cur = if n == 1 {
        "[v0]".to_string()
    } else {
        let mut concat_inputs = String::new();
        for i in 0..n {
            concat_inputs.push_str(&format!("[v{i}]"));
        }
        chains.push(format!("{concat_inputs}concat=n={n}:v=1:a=0[vcat]"));
        "[vcat]".to_string()
    };

    append_aspect_filter(
        &mut chains,
        &mut v_cur,
        project,
        target_height,
        src_w,
        src_h,
    );

    let (v_fi, v_fo) = clamp_fade_pair(
        project.video_fade_in_sec,
        project.video_fade_out_sec,
        out_dur,
    );
    let mut v_fades = Vec::new();
    if v_fi > 0.01 {
        v_fades.push(format!("fade=t=in:st=0:d={v_fi:.3}"));
    }
    if v_fo > 0.01 {
        let st = (out_dur - v_fo).max(0.0);
        v_fades.push(format!("fade=t=out:st={st:.3}:d={v_fo:.3}"));
    }
    if !v_fades.is_empty() {
        chains.push(format!("{v_cur}{}[vout]", v_fades.join(",")));
        v_cur = "[vout]".to_string();
    }

    (chains.join(";"), v_cur)
}

/// Builds verified FFmpeg video encoder CLI arguments for H.264, HEVC, and AV1 across
/// NVENC, AMF, QSV, and software (`libx264` / `libx265`) encoders.
pub fn build_nle_codec_args(
    codec: &str,
    bitrate_kbps: Option<u32>,
    maxrate_kbps: Option<u32>,
) -> Vec<String> {
    let br_triplet = bitrate_kbps.map(|br| {
        let br = br.max(100);
        let max_br = maxrate_kbps
            .unwrap_or_else(|| ((br as f32) * 1.05).round().max(br as f32) as u32)
            .max(br);
        let buf_br = br;
        (format!("{br}k"), format!("{max_br}k"), format!("{buf_br}k"))
    });

    match codec {
        "h264_nvenc" => {
            let mut args = vec![
                "-c:v".into(),
                "h264_nvenc".into(),
                "-preset".into(),
                "p5".into(),
                "-rc".into(),
                "vbr".into(),
            ];
            if let Some((b, m, buf)) = br_triplet {
                args.extend([
                    "-b:v".into(),
                    b,
                    "-maxrate".into(),
                    m,
                    "-bufsize".into(),
                    buf,
                ]);
            } else {
                args.extend([
                    "-cq".into(),
                    "19".into(),
                    "-b:v".into(),
                    "14M".into(),
                    "-maxrate".into(),
                    "20M".into(),
                    "-bufsize".into(),
                    "28M".into(),
                ]);
            }
            args.extend([
                "-forced-idr".into(),
                "1".into(),
                "-pix_fmt".into(),
                "nv12".into(),
            ]);
            args
        }
        "hevc_nvenc" => {
            let mut args = vec![
                "-c:v".into(),
                "hevc_nvenc".into(),
                "-preset".into(),
                "p5".into(),
                "-profile".into(),
                "main".into(),
                "-rc".into(),
                "vbr".into(),
            ];
            if let Some((b, m, buf)) = br_triplet {
                args.extend([
                    "-b:v".into(),
                    b,
                    "-maxrate".into(),
                    m,
                    "-bufsize".into(),
                    buf,
                ]);
            } else {
                args.extend([
                    "-cq".into(),
                    "21".into(),
                    "-b:v".into(),
                    "12M".into(),
                    "-maxrate".into(),
                    "18M".into(),
                    "-bufsize".into(),
                    "24M".into(),
                ]);
            }
            args.extend([
                "-forced-idr".into(),
                "1".into(),
                "-pix_fmt".into(),
                "nv12".into(),
                "-tag:v".into(),
                "hvc1".into(),
            ]);
            args
        }
        "av1_nvenc" => {
            // Verified on BtbN FFmpeg: av1_nvenc has NO `-profile` option; `-cq` is 0..63; `-forced-idr` is hyphenated.
            let mut args = vec![
                "-c:v".into(),
                "av1_nvenc".into(),
                "-preset".into(),
                "p5".into(),
                "-rc".into(),
                "vbr".into(),
            ];
            if let Some((b, m, buf)) = br_triplet {
                args.extend([
                    "-b:v".into(),
                    b,
                    "-maxrate".into(),
                    m,
                    "-bufsize".into(),
                    buf,
                ]);
            } else {
                args.extend([
                    "-cq".into(),
                    "26".into(),
                    "-b:v".into(),
                    "10M".into(),
                    "-maxrate".into(),
                    "16M".into(),
                    "-bufsize".into(),
                    "20M".into(),
                ]);
            }
            args.extend([
                "-forced-idr".into(),
                "1".into(),
                "-pix_fmt".into(),
                "nv12".into(),
            ]);
            args
        }
        "h264_amf" => {
            let mut args = vec![
                "-c:v".into(),
                "h264_amf".into(),
                "-usage".into(),
                "transcoding".into(),
                "-quality".into(),
                "balanced".into(),
                "-profile".into(),
                "high".into(),
                "-rc".into(),
                "vbr_peak".into(),
            ];
            if let Some((b, m, buf)) = br_triplet {
                args.extend([
                    "-b:v".into(),
                    b,
                    "-maxrate".into(),
                    m,
                    "-bufsize".into(),
                    buf,
                ]);
            } else {
                args.extend([
                    "-b:v".into(),
                    "14M".into(),
                    "-maxrate".into(),
                    "20M".into(),
                    "-bufsize".into(),
                    "28M".into(),
                ]);
            }
            args.extend([
                "-bf".into(),
                "0".into(),
                "-async_depth".into(),
                "4".into(),
                "-pix_fmt".into(),
                "nv12".into(),
            ]);
            args
        }
        "hevc_amf" => {
            // Verified on BtbN FFmpeg: hevc_amf does NOT support `-bf`, `-header_spacing`, or `-frame_skipping`.
            let mut args = vec![
                "-c:v".into(),
                "hevc_amf".into(),
                "-usage".into(),
                "transcoding".into(),
                "-quality".into(),
                "balanced".into(),
                "-profile".into(),
                "main".into(),
                "-rc".into(),
                "vbr_peak".into(),
            ];
            if let Some((b, m, buf)) = br_triplet {
                args.extend([
                    "-b:v".into(),
                    b,
                    "-maxrate".into(),
                    m,
                    "-bufsize".into(),
                    buf,
                ]);
            } else {
                args.extend([
                    "-b:v".into(),
                    "12M".into(),
                    "-maxrate".into(),
                    "18M".into(),
                    "-bufsize".into(),
                    "24M".into(),
                ]);
            }
            args.extend([
                "-header_insertion_mode".into(),
                "gop".into(),
                "-async_depth".into(),
                "4".into(),
                "-skip_frame".into(),
                "false".into(),
                "-pix_fmt".into(),
                "nv12".into(),
                "-tag:v".into(),
                "hvc1".into(),
            ]);
            args
        }
        "av1_amf" => {
            // Verified on BtbN FFmpeg: av1_amf does NOT support `-header_spacing` or `-frame_skipping`.
            let mut args = vec![
                "-c:v".into(),
                "av1_amf".into(),
                "-usage".into(),
                "transcoding".into(),
                "-quality".into(),
                "balanced".into(),
                "-profile".into(),
                "main".into(),
                "-rc".into(),
                "vbr_peak".into(),
            ];
            if let Some((b, m, buf)) = br_triplet {
                args.extend([
                    "-b:v".into(),
                    b,
                    "-maxrate".into(),
                    m,
                    "-bufsize".into(),
                    buf,
                ]);
            } else {
                args.extend([
                    "-b:v".into(),
                    "10M".into(),
                    "-maxrate".into(),
                    "16M".into(),
                    "-bufsize".into(),
                    "20M".into(),
                ]);
            }
            args.extend([
                "-header_insertion_mode".into(),
                "gop".into(),
                "-bf".into(),
                "0".into(),
                "-async_depth".into(),
                "4".into(),
                "-skip_frame".into(),
                "false".into(),
                "-pix_fmt".into(),
                "nv12".into(),
            ]);
            args
        }
        "h264_qsv" => {
            let mut args = vec![
                "-c:v".into(),
                "h264_qsv".into(),
                "-preset".into(),
                "veryfast".into(),
            ];
            if let Some((b, m, buf)) = br_triplet {
                args.extend([
                    "-b:v".into(),
                    b,
                    "-maxrate".into(),
                    m,
                    "-bufsize".into(),
                    buf,
                ]);
            } else {
                args.extend(["-global_quality".into(), "20".into()]);
            }
            args.extend([
                "-async_depth".into(),
                "4".into(),
                "-pix_fmt".into(),
                "nv12".into(),
            ]);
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
            ];
            if let Some((b, m, buf)) = br_triplet {
                args.extend([
                    "-b:v".into(),
                    b,
                    "-maxrate".into(),
                    m,
                    "-bufsize".into(),
                    buf,
                ]);
            } else {
                args.extend(["-global_quality".into(), "22".into()]);
            }
            args.extend([
                "-async_depth".into(),
                "4".into(),
                "-pix_fmt".into(),
                "nv12".into(),
                "-tag:v".into(),
                "hvc1".into(),
            ]);
            args
        }
        "av1_qsv" => {
            // Verified on BtbN FFmpeg: av1_qsv requires `nv12` (no yuv420p) and has no `-tier` / `-idr_interval`.
            let mut args = vec![
                "-c:v".into(),
                "av1_qsv".into(),
                "-preset".into(),
                "veryfast".into(),
                "-profile".into(),
                "main".into(),
            ];
            if let Some((b, m, buf)) = br_triplet {
                args.extend([
                    "-b:v".into(),
                    b,
                    "-maxrate".into(),
                    m,
                    "-bufsize".into(),
                    buf,
                ]);
            } else {
                args.extend(["-global_quality".into(), "25".into()]);
            }
            args.extend([
                "-async_depth".into(),
                "4".into(),
                "-pix_fmt".into(),
                "nv12".into(),
            ]);
            args
        }
        "libx265" => {
            let mut args = vec![
                "-c:v".into(),
                "libx265".into(),
                "-preset".into(),
                "veryfast".into(),
            ];
            if let Some((b, m, buf)) = br_triplet {
                args.extend([
                    "-b:v".into(),
                    b,
                    "-maxrate".into(),
                    m,
                    "-bufsize".into(),
                    buf,
                ]);
            } else {
                args.extend(["-crf".into(), "22".into()]);
            }
            args.extend([
                "-pix_fmt".into(),
                "yuv420p".into(),
                "-tag:v".into(),
                "hvc1".into(),
            ]);
            args
        }
        _ => {
            let mut args = vec![
                "-c:v".into(),
                "libx264".into(),
                "-preset".into(),
                "veryfast".into(),
            ];
            if let Some((b, m, buf)) = br_triplet {
                args.extend([
                    "-b:v".into(),
                    b,
                    "-maxrate".into(),
                    m,
                    "-bufsize".into(),
                    buf,
                ]);
            } else {
                args.extend(["-crf".into(), "19".into()]);
            }
            args.extend(["-pix_fmt".into(), "yuv420p".into()]);
            args
        }
    }
}

fn normalize_video_codec(codec: &str) -> &'static str {
    match codec.trim().to_ascii_lowercase().as_str() {
        "av1" => "av1",
        "hevc" | "h265" => "hevc",
        _ => "h264",
    }
}

fn normalize_encoder_pref(pref: &str) -> &'static str {
    match pref.trim().to_ascii_lowercase().as_str() {
        "nvenc" => "nvenc",
        "amf" => "amf",
        "qsv" => "qsv",
        "cpu" => "cpu",
        _ => "auto",
    }
}

/// Builds the ordered fallback chain for `(video_codec, encoder_pref)`:
/// `av1 -> hevc -> h264 -> software (libx265/libx264)`.
pub(crate) fn build_codec_fallback_chain(
    video_codec: &str,
    encoder_pref: &str,
    adapter_name: &str,
) -> Vec<&'static str> {
    let family = normalize_video_codec(video_codec);
    let pref = normalize_encoder_pref(encoder_pref);

    if pref == "cpu" {
        return match family {
            "av1" | "hevc" => vec!["libx265", "libx264"],
            _ => vec!["libx264"],
        };
    }

    let vendors: &[&str] = match pref {
        "nvenc" => &["nvenc"],
        "amf" => &["amf"],
        "qsv" => &["qsv"],
        _ => {
            let lower = adapter_name.to_ascii_lowercase();
            if lower.contains("amd") || lower.contains("radeon") {
                &["amf", "nvenc", "qsv"]
            } else if lower.contains("intel")
                && !lower.contains("nvidia")
                && !lower.contains("geforce")
            {
                &["qsv", "nvenc", "amf"]
            } else {
                &["nvenc", "amf", "qsv"]
            }
        }
    };

    let families: &[&str] = match family {
        "av1" => &["av1", "hevc", "h264"],
        "hevc" => &["hevc", "h264"],
        _ => &["h264"],
    };

    let mut out = Vec::new();
    for &fam in families {
        for &ven in vendors {
            let enc = match (fam, ven) {
                ("av1", "nvenc") => "av1_nvenc",
                ("av1", "amf") => "av1_amf",
                ("av1", "qsv") => "av1_qsv",
                ("hevc", "nvenc") => "hevc_nvenc",
                ("hevc", "amf") => "hevc_amf",
                ("hevc", "qsv") => "hevc_qsv",
                ("h264", "nvenc") => "h264_nvenc",
                ("h264", "amf") => "h264_amf",
                ("h264", "qsv") => "h264_qsv",
                _ => continue,
            };
            out.push(enc);
        }
    }
    if matches!(family, "av1" | "hevc") {
        out.push("libx265");
    }
    out.push("libx264");
    out
}

fn is_hardware_codec(codec: &str) -> bool {
    codec.ends_with("_nvenc") || codec.ends_with("_amf") || codec.ends_with("_qsv")
}

fn probe_nle_encoder(ffmpeg: &Path, video_codec: &str, encoder_pref: &str) -> String {
    let fam = normalize_video_codec(video_codec);
    let pref = normalize_encoder_pref(encoder_pref);
    let cache_key = format!("{fam}|{pref}");
    if let Some(cached) = NLE_ENCODER_CACHE
        .lock()
        .as_ref()
        .and_then(|m| m.get(&cache_key))
        .cloned()
    {
        return cached;
    }

    let adapter = detected_gpu_adapter_name();
    let chain = build_codec_fallback_chain(fam, pref, &adapter);
    let mut chosen = "libx264".to_string();

    for codec in chain {
        if codec == "libx264" {
            chosen = "libx264".to_string();
            break;
        }
        let mut cmd = Command::new(ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=320x180:d=0.1",
            "-frames:v",
            "2",
        ]);
        cmd.args(build_nle_codec_args(codec, Some(1500), None));
        cmd.args(["-f", "null", "-"]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if run_cmd_output_in_job(&mut cmd).is_ok_and(|o| o.status.success()) {
            chosen = codec.to_string();
            break;
        }
    }

    NLE_ENCODER_CACHE
        .lock()
        .get_or_insert_with(HashMap::new)
        .insert(cache_key, chosen.clone());
    chosen
}

fn unique_mp4_path(dir: &Path, base_stem: &str) -> PathBuf {
    let first = dir.join(format!("{base_stem}.mp4"));
    if !first.exists() {
        return first;
    }
    for n in 2..=9999u32 {
        let candidate = dir.join(format!("{base_stem}_{n}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{base_stem}_{}.mp4", next_unique_id()))
}

/// Remaps source clip bookmarks into the exported NLE timeline, adjusting for cut segments and
/// per-segment speed ramps. Bookmarks that fall inside cut segments are omitted.
pub(crate) fn remap_bookmarks_for_project(
    bookmarks: &[ClipBookmark],
    project: &ClipNleProject,
) -> Vec<ClipBookmark> {
    let kept = project.kept_segments();
    let mut out = Vec::new();

    for bm in bookmarks {
        if !bm.time_sec.is_finite() {
            continue;
        }
        let mut out_offset = 0.0_f32;
        for seg in &kept {
            let speed = clamp_finite(seg.speed, 0.25, 4.0, 1.0);
            let span = (seg.end_sec - seg.start_sec).max(0.0);
            if bm.time_sec >= seg.start_sec && bm.time_sec <= seg.end_sec {
                let mapped = out_offset + (bm.time_sec - seg.start_sec) / speed;
                out.push(ClipBookmark {
                    time_sec: mapped,
                    label: bm.label.clone(),
                });
                break;
            }
            out_offset += span / speed;
        }
    }

    out.sort_by(|a, b| a.time_sec.total_cmp(&b.time_sec));
    out
}

#[allow(clippy::too_many_arguments)]
fn run_nle_ffmpeg_encode(
    ffmpeg: &Path,
    clip_path: &str,
    project: &ClipNleProject,
    track_info: &ClipTrackInfo,
    codec: &str,
    target_height: Option<u32>,
    video_bitrate_kbps: Option<u32>,
    maxrate_kbps: Option<u32>,
    audio_kbps: u32,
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
        "-i",
        clip_path,
    ]);

    if track_info.audio_stream_count > 0 {
        let (filter_complex, v_label, a_label) = build_nle_filter_complex(
            project,
            track_info.has_separate_tracks,
            target_height,
            track_info.width,
            track_info.height,
        );
        cmd.args([
            "-filter_complex",
            &filter_complex,
            "-map",
            &v_label,
            "-map",
            &a_label,
        ]);
        cmd.args(build_nle_codec_args(
            codec,
            video_bitrate_kbps,
            maxrate_kbps,
        ));
        cmd.args([
            "-c:a",
            "aac",
            "-b:a",
            &format!("{audio_kbps}k"),
            "-ac",
            "2",
            "-ar",
            "48000",
        ]);
    } else {
        let (filter_complex, v_label) = build_nle_video_only_filter_complex(
            project,
            target_height,
            track_info.width,
            track_info.height,
        );
        cmd.args(["-filter_complex", &filter_complex, "-map", &v_label, "-an"]);
        cmd.args(build_nle_codec_args(
            codec,
            video_bitrate_kbps,
            maxrate_kbps,
        ));
    }

    cmd.args(["-movflags", "+faststart", &tmp_out.to_string_lossy()]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = run_cmd_output_in_job(&mut cmd).map_err(|e| format!("NLE export failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("FFmpeg NLE export failed with codec {codec}.")
        } else {
            err
        });
    }
    Ok(())
}

/// Runs an NLE encode with automatic fallback from any hardware codec to `libx264`.
#[allow(clippy::too_many_arguments)]
fn run_nle_encode_with_hw_fallback(
    ffmpeg: &Path,
    clip_path: &str,
    project: &ClipNleProject,
    track_info: &ClipTrackInfo,
    active_codec: &mut String,
    target_height: Option<u32>,
    video_bitrate_kbps: Option<u32>,
    maxrate_kbps: Option<u32>,
    audio_kbps: u32,
    tmp_out: &Path,
) -> Result<(), String> {
    let first_res = run_nle_ffmpeg_encode(
        ffmpeg,
        clip_path,
        project,
        track_info,
        active_codec,
        target_height,
        video_bitrate_kbps,
        maxrate_kbps,
        audio_kbps,
        tmp_out,
    );
    if first_res.is_err() && is_hardware_codec(active_codec) {
        *active_codec = "libx264".to_string();
        run_nle_ffmpeg_encode(
            ffmpeg,
            clip_path,
            project,
            track_info,
            active_codec,
            target_height,
            video_bitrate_kbps,
            maxrate_kbps,
            audio_kbps,
            tmp_out,
        )
    } else {
        first_res
    }
}

/// Atomically replaces `dst` with `src` only if `src` exists and has `len > 0`.
fn replace_temp_if_non_empty(src: &Path, dst: &Path) -> bool {
    let non_empty = fs::metadata(src).is_ok_and(|m| m.len() > 0);
    if !non_empty {
        return false;
    }
    fs::rename(src, dst).is_ok()
}

/// Encodes a size-cap retry into an isolated `TempFileGuard` (with HW -> `libx264` fallback)
/// and atomically swaps it into `primary_tmp` only on success with `size > 0`, ensuring a failed
/// retry can never truncate or corrupt a previously succeeded export.
#[allow(clippy::too_many_arguments)]
fn run_nle_retry_into_temp(
    ffmpeg: &Path,
    clip_path: &str,
    project: &ClipNleProject,
    track_info: &ClipTrackInfo,
    active_codec: &mut String,
    target_height: Option<u32>,
    video_bitrate_kbps: Option<u32>,
    maxrate_kbps: Option<u32>,
    audio_kbps: u32,
    out_dir: &Path,
    stem: &str,
    primary_tmp: &Path,
) -> bool {
    let mut retry_guard =
        TempFileGuard::new(out_dir.join(format!(".{stem}_nle_retry_{}.tmp.mp4", next_unique_id())));
    let res = run_nle_encode_with_hw_fallback(
        ffmpeg,
        clip_path,
        project,
        track_info,
        active_codec,
        target_height,
        video_bitrate_kbps,
        maxrate_kbps,
        audio_kbps,
        retry_guard.path(),
    );
    if res.is_ok() && replace_temp_if_non_empty(retry_guard.path(), primary_tmp) {
        retry_guard.disarm();
        true
    } else {
        false
    }
}

/// Exports a full multi-segment NLE project to MP4 with speed ramps, multi-track Game+Mic audio
/// mixing, 9:16 vertical blur/crop formatting, fades, HEVC/AV1/H.264 GPU encoding (with automatic
/// fallback), and optional Discord tier size-budget enforcement.
pub fn export_nle_clip(
    clip_path: &str,
    project: &ClipNleProject,
    tier: Option<DiscordTier>,
    video_codec: &str,
    encoder_pref: &str,
    output_dir: &str,
) -> Result<SavedClipInfo, String> {
    let src = Path::new(clip_path);
    if !src.exists() {
        return Err("Clip file not found.".into());
    }
    let ffmpeg = check_studio_tools()
        .ffmpeg_path
        .ok_or_else(|| "FFmpeg not installed yet.".to_string())?;

    let track_info = probe_clip_tracks(clip_path);
    if !track_info.duration_sec.is_finite() || track_info.duration_sec <= 0.0 {
        return Err("Could not determine clip duration (ffprobe/ffmpeg failed).".into());
    }

    let mut sanitized = project.clone();
    sanitized.sanitize(track_info.duration_sec);
    let out_dur = sanitized.output_duration_sec();
    if !out_dur.is_finite() || out_dur <= 0.05 {
        return Err("NLE project has no kept duration to export.".into());
    }

    let out_dir = clips_output_dir(output_dir);
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
    let out_path = match tier {
        Some(t) => unique_mp4_path(&out_dir, &format!("{stem}_{}", t.file_suffix())),
        None => unique_mp4_path(&out_dir, &format!("{stem}_edit")),
    };

    let mut tmp_guard =
        TempFileGuard::new(out_dir.join(format!(".{stem}_nle_{}.tmp.mp4", next_unique_id())));

    let mut active_codec = probe_nle_encoder(&ffmpeg, video_codec, encoder_pref);

    match tier {
        Some(DiscordTier::NitroOriginal) => {
            run_nle_encode_with_hw_fallback(
                &ffmpeg,
                clip_path,
                &sanitized,
                &track_info,
                &mut active_codec,
                None,
                None,
                None,
                192,
                tmp_guard.path(),
            )?;

            // Enforce 500 MB Discord Nitro cap if a long HQ export ever exceeds it.
            let limit_bytes =
                ((DiscordTier::NitroOriginal.limit_mb() as f64) * 1024.0 * 1024.0) as u64 - 32_768;
            if let Ok(meta) = fs::metadata(tmp_guard.path()) {
                if meta.len() >= limit_bytes && meta.len() > 0 {
                    if let Ok(mut plan) = compute_discord_bitrate_plan(
                        out_dur,
                        DiscordTier::NitroOriginal.target_mib() * 0.85,
                        14_000,
                    ) {
                        plan.max_kbps = ((plan.video_kbps as f32) * 1.02).round() as u32;
                        let _ = run_nle_retry_into_temp(
                            &ffmpeg,
                            clip_path,
                            &sanitized,
                            &track_info,
                            &mut active_codec,
                            plan.max_height,
                            Some(plan.video_kbps),
                            Some(plan.max_kbps),
                            plan.audio_kbps,
                            &out_dir,
                            stem,
                            tmp_guard.path(),
                        );
                    }
                }
            }
        }
        Some(t) => {
            let mut plan = compute_discord_bitrate_plan(out_dur, t.target_mib(), 14_000)?;
            let limit_bytes = ((t.limit_mb() as f64) * 1024.0 * 1024.0) as u64 - 32_768;

            run_nle_encode_with_hw_fallback(
                &ffmpeg,
                clip_path,
                &sanitized,
                &track_info,
                &mut active_codec,
                plan.max_height,
                Some(plan.video_kbps),
                Some(plan.max_kbps),
                plan.audio_kbps,
                tmp_guard.path(),
            )?;

            // Strict post-encode size verification with isolated 0.85x bitrate retry if oversized.
            for _ in 0..2 {
                let Ok(meta) = fs::metadata(tmp_guard.path()) else {
                    break;
                };
                if meta.len() < limit_bytes || meta.len() == 0 {
                    break;
                }
                let ratio = (limit_bytes as f64 / meta.len() as f64) * 0.85;
                let retry_video = ((plan.video_kbps as f64 * ratio).floor() as u32).max(100);
                if retry_video >= plan.video_kbps {
                    break;
                }
                plan.video_kbps = retry_video;
                plan.max_kbps = ((retry_video as f32) * 1.02)
                    .round()
                    .max(retry_video as f32) as u32;
                plan.buf_kbps = retry_video;
                if retry_video < 450 {
                    plan.max_height = Some(360);
                } else if retry_video < 900 {
                    plan.max_height = Some(480);
                }
                if !run_nle_retry_into_temp(
                    &ffmpeg,
                    clip_path,
                    &sanitized,
                    &track_info,
                    &mut active_codec,
                    plan.max_height,
                    Some(plan.video_kbps),
                    Some(plan.max_kbps),
                    plan.audio_kbps,
                    &out_dir,
                    stem,
                    tmp_guard.path(),
                ) {
                    break;
                }
            }
        }
        None => {
            run_nle_encode_with_hw_fallback(
                &ffmpeg,
                clip_path,
                &sanitized,
                &track_info,
                &mut active_codec,
                None,
                None,
                None,
                192,
                tmp_guard.path(),
            )?;
        }
    }

    if !fs::metadata(tmp_guard.path()).is_ok_and(|m| m.len() > 0) {
        return Err("Exported MP4 file was empty after encoding.".into());
    }

    fs::rename(tmp_guard.path(), &out_path)
        .map_err(|e| format!("Failed to finalize exported clip: {e}"))?;
    tmp_guard.disarm();

    let out_path_str = out_path.to_string_lossy().to_string();
    let src_meta = load_clip_sidecar(clip_path);
    let source_bookmarks = if !sanitized.bookmarks.is_empty() {
        &sanitized.bookmarks
    } else {
        &src_meta.bookmarks
    };
    let adjusted_bookmarks = remap_bookmarks_for_project(source_bookmarks, &sanitized);

    if !src_meta.game_name.is_empty() || !adjusted_bookmarks.is_empty() {
        let out_sidecar = ClipSidecarMeta {
            game_name: src_meta.game_name.clone(),
            has_separate_tracks: false,
            bookmarks: adjusted_bookmarks.clone(),
            project: None,
        };
        let _ = save_clip_sidecar(&out_path_str, &out_sidecar);
    }

    let file_meta = fs::metadata(&out_path).ok();
    let size_bytes = file_meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let modified_epoch = file_meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let out_tracks = probe_clip_tracks(&out_path_str);
    let final_dur = if out_tracks.duration_sec > 0.0 {
        out_tracks.duration_sec
    } else {
        out_dur
    };
    let thumb_path = ensure_clip_thumbnail(&out_path, final_dur);
    let name = out_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Clip")
        .to_string();

    Ok(SavedClipInfo {
        path: out_path_str,
        name,
        duration_sec: final_dur,
        size_bytes,
        modified_epoch,
        thumb_path,
        is_discord_compressed: tier.is_some(),
        game_name: src_meta.game_name,
        has_separate_tracks: false,
        bookmarks: adjusted_bookmarks,
    })
}

// ============================================================================
// 5. Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use audio_core::ClipAudioMix;

    #[test]
    fn atempo_chaining_covers_full_quarter_to_quadruple_speed_range() {
        assert_eq!(build_atempo_chain(0.25), "atempo=0.5,atempo=0.5");
        assert_eq!(build_atempo_chain(0.5), "atempo=0.5");
        assert_eq!(build_atempo_chain(1.0), "");
        assert_eq!(build_atempo_chain(1.5), "atempo=1.5");
        assert_eq!(build_atempo_chain(2.0), "atempo=2.0");
        assert_eq!(build_atempo_chain(3.0), "atempo=2.0,atempo=1.5");
        assert_eq!(build_atempo_chain(4.0), "atempo=2.0,atempo=2.0");

        // Clamping extreme/non-finite inputs
        assert_eq!(build_atempo_chain(0.1), "atempo=0.5,atempo=0.5");
        assert_eq!(build_atempo_chain(9.0), "atempo=2.0,atempo=2.0");
        assert_eq!(build_atempo_chain(f32::NAN), "");
    }

    #[test]
    fn filter_complex_single_segment_vs_multi_segment_with_cut() {
        let single = ClipNleProject::new_full(12.0);
        let (fc1, v1, a1) = build_nle_filter_complex(&single, false, None, 1920, 1080);
        assert_eq!(v1, "[v0]");
        assert_eq!(a1, "[a0]");
        assert!(!fc1.contains("concat="));
        assert!(fc1.contains("[0:v]trim=start=0.000:end=12.000,setpts=(PTS-STARTPTS)/1.0000[v0]"));
        assert!(fc1
            .contains("[0:a:0]atrim=start=0.000:end=12.000,asetpts=PTS-STARTPTS,volume=1.000[a0]"));

        // 3 segments where middle segment is cut -> concat=n=2:v=1:a=1
        let mut multi = ClipNleProject {
            segments: vec![
                ClipSegment {
                    start_sec: 0.0,
                    end_sec: 4.0,
                    speed: 1.0,
                    enabled: true,
                },
                ClipSegment {
                    start_sec: 4.0,
                    end_sec: 7.0,
                    speed: 1.0,
                    enabled: false,
                },
                ClipSegment {
                    start_sec: 7.0,
                    end_sec: 12.0,
                    speed: 2.0,
                    enabled: true,
                },
            ],
            ..Default::default()
        };
        multi.sanitize(12.0);
        let (fc2, v2, a2) = build_nle_filter_complex(&multi, false, None, 1920, 1080);
        assert_eq!(v2, "[vcat]");
        assert_eq!(a2, "[acat]");
        assert!(fc2.contains("[v0][a0][v1][a1]concat=n=2:v=1:a=1[vcat][acat]"));
        assert!(fc2.contains("trim=start=7.000:end=12.000,setpts=(PTS-STARTPTS)/2.0000[v1]"));
        assert!(fc2.contains("atempo=2.0[a1]"));
        assert!(!fc2.contains("start=4.000:end=7.000"));
    }

    #[test]
    fn filter_complex_three_track_vs_legacy_single_track_audio_mix() {
        let project = ClipNleProject {
            segments: vec![ClipSegment {
                start_sec: 1.0,
                end_sec: 6.0,
                speed: 0.25,
                enabled: true,
            }],
            audio_mix: ClipAudioMix {
                game_volume: 1.25,
                mic_volume: 0.8,
                mute_game: false,
                mute_mic: false,
                fade_in_sec: 0.0,
                fade_out_sec: 0.0,
            },
            ..Default::default()
        };

        let (fc_3, _, a_3) = build_nle_filter_complex(&project, true, None, 1920, 1080);
        assert!(fc_3
            .contains("[0:a:1]atrim=start=1.000:end=6.000,asetpts=PTS-STARTPTS,volume=1.250[ag0]"));
        assert!(fc_3
            .contains("[0:a:2]atrim=start=1.000:end=6.000,asetpts=PTS-STARTPTS,volume=0.800[am0]"));
        assert!(fc_3.contains(
            "[ag0][am0]amix=inputs=2:duration=longest:normalize=0,atempo=0.5,atempo=0.5[a0]"
        ));
        assert!(fc_3.contains("alimiter=limit=0.95[aout]"));
        assert_eq!(a_3, "[aout]");

        // Muted mic on 3-track sets mic volume to 0.000
        let mut muted_proj = project.clone();
        muted_proj.audio_mix.mute_mic = true;
        muted_proj.audio_mix.game_volume = 0.9;
        let (fc_muted, _, a_muted) = build_nle_filter_complex(&muted_proj, true, None, 1920, 1080);
        assert!(fc_muted
            .contains("[0:a:2]atrim=start=1.000:end=6.000,asetpts=PTS-STARTPTS,volume=0.000[am0]"));
        assert!(!fc_muted.contains("alimiter"));
        assert_eq!(a_muted, "[a0]");

        // Legacy single track uses [0:a:0] and omits amix
        let (fc_1, _, a_1) = build_nle_filter_complex(&project, false, None, 1920, 1080);
        assert!(fc_1.contains("[0:a:0]atrim=start=1.000:end=6.000,asetpts=PTS-STARTPTS,volume=1.250,atempo=0.5,atempo=0.5[a0]"));
        assert!(!fc_1.contains("amix="));
        assert!(fc_1.contains("alimiter=limit=0.95[aout]"));
        assert_eq!(a_1, "[aout]");
    }

    #[test]
    fn filter_complex_vertical_blur_and_crop_with_pan_bounds() {
        let mut blur_proj = ClipNleProject::new_full(10.0);
        blur_proj.aspect_mode = ClipAspectMode::Vertical9x16Blur;

        // Full resolution -> 1080x1920
        let (fc_hd, v_hd, _) = build_nle_filter_complex(&blur_proj, false, None, 1920, 1080);
        assert_eq!(v_hd, "[vasp]");
        assert!(fc_hd.contains("split=2[vbg_in][vfg_in]"));
        assert!(fc_hd.contains("scale=1080:1920:force_original_aspect_ratio=increase:flags=fast_bilinear,crop=1080:1920,boxblur=20:5[vbg]"));
        assert!(fc_hd.contains("[vfg_in]scale=1080:-2:flags=lanczos[vfg]"));
        assert!(fc_hd.contains("[vbg][vfg]overlay=(W-w)/2:(H-h)/2[vasp]"));

        // Compact Discord tier (720) -> 720x1280
        let (fc_720, _, _) = build_nle_filter_complex(&blur_proj, false, Some(720), 1920, 1080);
        assert!(fc_720.contains("scale=720:1280:force_original_aspect_ratio=increase"));
        assert!(fc_720.contains("crop=720:1280,boxblur=20:5[vbg]"));
        assert!(fc_720.contains("[vfg_in]scale=720:-2:flags=lanczos[vfg]"));

        // Vertical9x16Crop pan clamping (-2.5 -> -1.0, +3.0 -> +1.0) with safe min/max guards
        let mut crop_proj = ClipNleProject::new_full(10.0);
        crop_proj.aspect_mode = ClipAspectMode::Vertical9x16Crop;
        crop_proj.crop_x_offset = -2.5;
        let (fc_left, _, _) = build_nle_filter_complex(&crop_proj, false, None, 1920, 1080);
        assert!(fc_left.contains(
            "crop='max(2,trunc(min(iw,ih*9/16)/2)*2)':'max(2,trunc(ih/2)*2)':'max(0,trunc((iw-max(2,trunc(min(iw,ih*9/16)/2)*2))*(0.5+0.5*-1.0000)))':0,scale=1080:1920:flags=lanczos[vasp]"
        ));

        crop_proj.crop_x_offset = 3.0;
        let (fc_right, _, _) = build_nle_filter_complex(&crop_proj, false, Some(720), 0, 0);
        assert!(fc_right.contains(
            "crop='max(2,trunc(min(iw,ih*9/16)/2)*2)':'max(2,trunc(ih/2)*2)':'max(0,trunc((iw-max(2,trunc(min(iw,ih*9/16)/2)*2))*(0.5+0.5*1.0000)))':0,scale=720:1280:flags=lanczos[vasp]"
        ));

        // Taller-than-9:16 source crops height safely without negative y offset
        let (fc_tall, _, _) = build_nle_filter_complex(&crop_proj, false, None, 720, 1600);
        assert!(fc_tall.contains(
            "crop='max(2,trunc(iw/2)*2)':'max(2,trunc(min(ih,iw*16/9)/2)*2)':0:'max(0,trunc((ih-max(2,trunc(min(ih,iw*16/9)/2)*2))*0.5))',scale=1080:1920:flags=lanczos[vasp]"
        ));

        // Original with target_height always forces even output height (even when ih is odd)
        let orig_proj = ClipNleProject::new_full(10.0);
        let (fc_orig, v_orig, _) =
            build_nle_filter_complex(&orig_proj, false, Some(721), 1920, 1080);
        assert_eq!(v_orig, "[vasp]");
        assert!(fc_orig.contains("scale=-2:'max(2,trunc(min(720,ih)/2)*2)':flags=lanczos[vasp]"));
    }

    #[test]
    fn replace_temp_if_non_empty_preserves_valid_primary_on_empty_or_missing_retry() {
        let dir = std::env::temp_dir().join(format!("jimpee_nle_retry_{}", next_unique_id()));
        fs::create_dir_all(&dir).unwrap();
        let primary = dir.join("primary.tmp.mp4");
        let empty_retry = dir.join("empty.tmp.mp4");
        let missing_retry = dir.join("missing.tmp.mp4");
        let good_retry = dir.join("good.tmp.mp4");

        fs::write(&primary, b"valid-first-encode").unwrap();
        fs::write(&empty_retry, b"").unwrap();
        fs::write(&good_retry, b"smaller-retry-encode").unwrap();

        assert!(!replace_temp_if_non_empty(&empty_retry, &primary));
        assert!(!replace_temp_if_non_empty(&missing_retry, &primary));
        assert_eq!(fs::read(&primary).unwrap(), b"valid-first-encode");

        assert!(replace_temp_if_non_empty(&good_retry, &primary));
        assert_eq!(fs::read(&primary).unwrap(), b"smaller-retry-encode");
        assert!(!good_retry.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filter_complex_clamps_video_and_audio_fades_safely_on_short_clips() {
        // 1.0s clip with 3.0s fade-in and 3.0s fade-out -> clamped proportionally to 0.5s + 0.5s
        let mut proj = ClipNleProject::new_full(1.0);
        proj.video_fade_in_sec = 3.0;
        proj.video_fade_out_sec = 3.0;
        proj.audio_mix.fade_in_sec = 3.0;
        proj.audio_mix.fade_out_sec = 3.0;

        let (fc, v, a) = build_nle_filter_complex(&proj, false, None, 1920, 1080);
        assert_eq!(v, "[vout]");
        assert_eq!(a, "[aout]");
        assert!(fc.contains("fade=t=in:st=0:d=0.500,fade=t=out:st=0.500:d=0.500[vout]"));
        assert!(fc.contains("afade=t=in:st=0:d=0.500,afade=t=out:st=0.500:d=0.500[aout]"));
    }

    #[test]
    fn codec_args_emit_verified_flags_and_never_emit_forbidden_flags() {
        // hevc_amf: MUST NOT emit -bf, -header_spacing, or -frame_skipping
        let hevc_amf = build_nle_codec_args("hevc_amf", Some(3000), Some(3200));
        assert!(hevc_amf.windows(2).any(|w| w == ["-c:v", "hevc_amf"]));
        assert!(hevc_amf.windows(2).any(|w| w == ["-usage", "transcoding"]));
        assert!(hevc_amf.windows(2).any(|w| w == ["-quality", "balanced"]));
        assert!(hevc_amf.windows(2).any(|w| w == ["-profile", "main"]));
        assert!(hevc_amf.windows(2).any(|w| w == ["-rc", "vbr_peak"]));
        assert!(hevc_amf
            .windows(2)
            .any(|w| w == ["-header_insertion_mode", "gop"]));
        assert!(hevc_amf.windows(2).any(|w| w == ["-async_depth", "4"]));
        assert!(hevc_amf.windows(2).any(|w| w == ["-skip_frame", "false"]));
        assert!(hevc_amf.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));
        assert!(!hevc_amf.iter().any(|a| a == "-bf"));
        assert!(!hevc_amf.iter().any(|a| a == "-header_spacing"));
        assert!(!hevc_amf.iter().any(|a| a == "-frame_skipping"));

        // av1_amf: uses -bf 0, -header_insertion_mode gop, -skip_frame false, NO -header_spacing/-frame_skipping
        let av1_amf = build_nle_codec_args("av1_amf", None, None);
        assert!(av1_amf.windows(2).any(|w| w == ["-c:v", "av1_amf"]));
        assert!(av1_amf.windows(2).any(|w| w == ["-profile", "main"]));
        assert!(av1_amf.windows(2).any(|w| w == ["-bf", "0"]));
        assert!(av1_amf
            .windows(2)
            .any(|w| w == ["-header_insertion_mode", "gop"]));
        assert!(av1_amf.windows(2).any(|w| w == ["-skip_frame", "false"]));
        assert!(av1_amf.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));
        assert!(!av1_amf.iter().any(|a| a == "-header_spacing"));
        assert!(!av1_amf.iter().any(|a| a == "-frame_skipping"));

        // av1_nvenc: MUST NOT emit -profile; -forced-idr hyphenated; -cq in 0..63 in HQ mode, omitted in bitrate mode
        let av1_nv_hq = build_nle_codec_args("av1_nvenc", None, None);
        assert!(av1_nv_hq.windows(2).any(|w| w == ["-c:v", "av1_nvenc"]));
        assert!(av1_nv_hq.windows(2).any(|w| w == ["-forced-idr", "1"]));
        assert!(av1_nv_hq.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));
        assert!(!av1_nv_hq.iter().any(|a| a == "-profile"));
        let cq_pos = av1_nv_hq.iter().position(|a| a == "-cq").expect("hq -cq");
        let cq_val: u32 = av1_nv_hq[cq_pos + 1].parse().expect("numeric cq");
        assert!(cq_val <= 63);

        let av1_nv_br = build_nle_codec_args("av1_nvenc", Some(2400), Some(2520));
        assert!(!av1_nv_br.iter().any(|a| a == "-profile"));
        assert!(!av1_nv_br.iter().any(|a| a == "-cq"));
        assert!(av1_nv_br.windows(2).any(|w| w == ["-b:v", "2400k"]));

        // av1_qsv: MUST emit -pix_fmt nv12 and NO -tier/-idr_interval
        let av1_qsv = build_nle_codec_args("av1_qsv", Some(2500), None);
        assert!(av1_qsv.windows(2).any(|w| w == ["-c:v", "av1_qsv"]));
        assert!(av1_qsv.windows(2).any(|w| w == ["-profile", "main"]));
        assert!(av1_qsv.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));
        assert!(!av1_qsv.iter().any(|a| a == "-tier"));
        assert!(!av1_qsv.iter().any(|a| a == "-idr_interval"));

        // Software fallbacks emit yuv420p
        let x264 = build_nle_codec_args("libx264", Some(2000), None);
        assert!(x264.windows(2).any(|w| w == ["-pix_fmt", "yuv420p"]));
        let x265 = build_nle_codec_args("libx265", None, None);
        assert!(x265.windows(2).any(|w| w == ["-pix_fmt", "yuv420p"]));
    }

    #[test]
    fn codec_fallback_chain_cascades_av1_to_hevc_to_h264_to_software() {
        let amd_chain = build_codec_fallback_chain("av1", "auto", "AMD Radeon RX 7900 XTX");
        assert_eq!(amd_chain[0], "av1_amf");
        assert!(amd_chain.contains(&"hevc_amf"));
        assert!(amd_chain.contains(&"h264_amf"));
        assert_eq!(*amd_chain.last().unwrap(), "libx264");

        let nv_chain = build_codec_fallback_chain("av1", "nvenc", "");
        assert_eq!(
            nv_chain,
            vec![
                "av1_nvenc",
                "hevc_nvenc",
                "h264_nvenc",
                "libx265",
                "libx264"
            ]
        );

        let cpu_chain = build_codec_fallback_chain("h264", "cpu", "");
        assert_eq!(cpu_chain, vec!["libx264"]);
    }

    #[test]
    fn sidecar_roundtrip_and_legacy_fallback() {
        let base = std::env::temp_dir().join(format!("jimpee_nle_sidecar_{}", next_unique_id()));
        let projects_dir = base.join("projects");
        let clip_file = base.join("highlight_clip.mp4");
        fs::create_dir_all(&base).unwrap();
        fs::write(&clip_file, b"fake mp4").unwrap();
        let clip_str = clip_file.to_string_lossy().to_string();

        // 1. Legacy `<clip>.jimpee.json` fallback when projects dir has no entry yet
        let legacy_meta = ClipSidecarMeta {
            game_name: "Valorant".into(),
            has_separate_tracks: true,
            bookmarks: vec![ClipBookmark {
                time_sec: 4.5,
                label: "Ace".into(),
            }],
            project: None,
        };
        let legacy_path = PathBuf::from(format!("{clip_str}.jimpee.json"));
        fs::write(
            &legacy_path,
            serde_json::to_string_pretty(&legacy_meta).unwrap(),
        )
        .unwrap();
        let loaded_legacy = load_clip_sidecar_in_dir(&projects_dir, &clip_str);
        assert_eq!(loaded_legacy, legacy_meta);

        // 2. Atomic save to projects dir takes precedence over legacy
        let mut proj = ClipNleProject::new_full(20.0);
        assert!(proj.split_at(10.0));
        proj.aspect_mode = ClipAspectMode::Vertical9x16Blur;
        let updated_meta = ClipSidecarMeta {
            game_name: "Counter-Strike 2".into(),
            has_separate_tracks: true,
            bookmarks: vec![ClipBookmark {
                time_sec: 12.25,
                label: "Clutch".into(),
            }],
            project: Some(proj),
        };
        save_clip_sidecar_in_dir(&projects_dir, &clip_str, &updated_meta).unwrap();
        let loaded_new = load_clip_sidecar_in_dir(&projects_dir, &clip_str);
        assert_eq!(loaded_new, updated_meta);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn probe_parsers_handle_ffprobe_json_and_ffmpeg_stderr() {
        let json = r#"{
            "streams": [
                {"codec_type": "video", "width": 2560, "height": 1440},
                {"codec_type": "audio"},
                {"codec_type": "audio"},
                {"codec_type": "audio"}
            ],
            "format": {"duration": "29.850000"}
        }"#;
        let info = parse_ffprobe_tracks_json(json).expect("ffprobe json");
        assert_eq!(info.audio_stream_count, 3);
        assert!(info.has_separate_tracks);
        assert_eq!(info.width, 2560);
        assert_eq!(info.height, 1440);
        assert!((info.duration_sec - 29.85).abs() < 0.01);

        let stderr = "\
Input #0, mov,mp4:
  Duration: 00:00:45.50, start: 0.000000, bitrate: 12000 kb/s
  Stream #0:0[0x1](und): Video: hevc (Main) (hvc1 / 0x31637668), yuv420p(tv), 1920x1080 [SAR 1:1 DAR 16:9], 60 fps
  Stream #0:1[0x2](und): Audio: aac (LC), 48000 Hz, stereo, fltp, 160 kb/s
";
        let fb = parse_ffmpeg_probe_stderr(stderr);
        assert_eq!(fb.audio_stream_count, 1);
        assert!(!fb.has_separate_tracks);
        assert_eq!(fb.width, 1920);
        assert_eq!(fb.height, 1080);
        assert!((fb.duration_sec - 45.5).abs() < 0.01);
    }

    #[test]
    fn preview_audio_mixer_soft_limits_and_applies_segment_boundary_fades() {
        // 1 second @ 48 kHz constant signal on game & mic
        let n = 48_000usize;
        let game = vec![0.8_f32; n];
        let mic = vec![0.8_f32; n];
        let project = ClipNleProject {
            segments: vec![ClipSegment {
                start_sec: 0.0,
                end_sec: 1.0,
                speed: 1.0,
                enabled: true,
            }],
            audio_mix: ClipAudioMix {
                game_volume: 2.0,
                mic_volume: 2.0,
                mute_game: false,
                mute_mic: false,
                fade_in_sec: 0.1,
                fade_out_sec: 0.1,
            },
            ..Default::default()
        };

        let (mixed, dur) = mix_preview_audio_pcm(&game, Some(&mic), &project);
        assert_eq!(mixed.len(), n);
        assert!((dur - 1.0).abs() < 1e-4);
        // First & last samples are faded to 0
        assert!(mixed[0].abs() < 1e-4);
        assert!(mixed[n - 1].abs() < 1e-4);
        // Middle sample is boosted (3.2 raw) -> smoothly soft-limited into (0.99, 1.0]
        let mid = mixed[n / 2];
        assert!(
            mid > 0.99 && mid <= 1.0,
            "expected soft-limited peak, got {mid}"
        );
    }

    #[test]
    fn remap_bookmarks_adjusts_for_cuts_and_speed_ramps() {
        let project = ClipNleProject {
            segments: vec![
                ClipSegment {
                    start_sec: 0.0,
                    end_sec: 4.0,
                    speed: 2.0, // 2.0s output
                    enabled: true,
                },
                ClipSegment {
                    start_sec: 4.0,
                    end_sec: 8.0,
                    speed: 1.0, // CUT
                    enabled: false,
                },
                ClipSegment {
                    start_sec: 8.0,
                    end_sec: 12.0,
                    speed: 0.5, // 8.0s output
                    enabled: true,
                },
            ],
            ..Default::default()
        };
        let bms = vec![
            ClipBookmark {
                time_sec: 2.0,
                label: "First".into(),
            },
            ClipBookmark {
                time_sec: 6.0,
                label: "Dropped".into(),
            },
            ClipBookmark {
                time_sec: 10.0,
                label: "Slowmo".into(),
            },
        ];
        let remapped = remap_bookmarks_for_project(&bms, &project);
        assert_eq!(remapped.len(), 2);
        assert_eq!(remapped[0].label, "First");
        assert!((remapped[0].time_sec - 1.0).abs() < 1e-4);
        assert_eq!(remapped[1].label, "Slowmo");
        assert!((remapped[1].time_sec - 6.0).abs() < 1e-4);
    }
}
