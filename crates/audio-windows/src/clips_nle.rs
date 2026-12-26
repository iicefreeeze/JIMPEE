//! Non-linear clip editing (NLE) sidecar metadata, track probing, preview audio, and export contracts.

use audio_core::{ClipBookmark, ClipNleProject};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipSidecarMeta {
    pub game_name: String,
    pub has_separate_tracks: bool,
    pub bookmarks: Vec<ClipBookmark>,
    pub project: Option<ClipNleProject>,
}

#[derive(Debug, Clone, Default)]
pub struct ClipTrackInfo {
    pub audio_stream_count: u32,
    pub has_separate_tracks: bool,
    pub duration_sec: f32,
    pub width: u32,
    pub height: u32,
}

pub fn load_clip_sidecar(clip_path: &str) -> ClipSidecarMeta {
    let _ = clip_path;
    ClipSidecarMeta::default()
}

pub fn save_clip_sidecar(clip_path: &str, meta: &ClipSidecarMeta) -> Result<(), String> {
    let _ = (clip_path, meta);
    Err("Not implemented yet".into())
}

pub fn probe_clip_tracks(clip_path: &str) -> ClipTrackInfo {
    let _ = clip_path;
    ClipTrackInfo::default()
}

pub fn render_nle_preview_audio(
    clip_path: &str,
    project: &ClipNleProject,
    has_separate_tracks: bool,
) -> Result<(Vec<f32>, f32), String> {
    let _ = (clip_path, project, has_separate_tracks);
    Err("Not implemented yet".into())
}

pub fn export_nle_clip(
    clip_path: &str,
    project: &ClipNleProject,
    tier: Option<crate::clips::DiscordTier>,
    video_codec: &str,
    encoder_pref: &str,
    output_dir: &str,
) -> Result<crate::clips::SavedClipInfo, String> {
    let _ = (
        clip_path,
        project,
        tier,
        video_codec,
        encoder_pref,
        output_dir,
    );
    Err("Not implemented yet".into())
}
