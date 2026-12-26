//! Active game detection and non-intrusive save toast overlay contracts for Clips.

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveGameInfo {
    pub exe_name: String,
    pub display_name: String,
    pub safe_prefix: String,
    pub is_fullscreen: bool,
}

/// Detects the currently focused foreground game window, if any.
pub fn detect_active_game() -> Option<ActiveGameInfo> {
    None
}

/// Displays a non-intrusive on-screen toast overlay when a clip or bookmark is saved.
pub fn show_clip_toast(title: &str, subtitle: &str) {
    let _ = (title, subtitle);
}
