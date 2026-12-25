use crate::theme::*;
use crate::widgets::*;
use audio_windows::{
    build_github_issue_url, format_github_issue_markdown, DiagnosticSnapshot, GITHUB_REPO,
};
use egui::{vec2, Align, Color32, CornerRadius, Layout, RichText, Stroke};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BugCategory {
    AudioMixer,
    MicAiNoise,
    Soundboard,
    Clips,
    CrashFreeze,
    Other,
}

impl BugCategory {
    pub const ALL: [BugCategory; 6] = [
        BugCategory::AudioMixer,
        BugCategory::MicAiNoise,
        BugCategory::Soundboard,
        BugCategory::Clips,
        BugCategory::CrashFreeze,
        BugCategory::Other,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            BugCategory::AudioMixer => "Audio / Mixer",
            BugCategory::MicAiNoise => "Mic / AI Noise",
            BugCategory::Soundboard => "Soundboard",
            BugCategory::Clips => "Clips",
            BugCategory::CrashFreeze => "Crash / Freeze",
            BugCategory::Other => "Other",
        }
    }
}

pub struct BugReportUiState {
    pub category: BugCategory,
    pub title: String,
    pub description: String,
    pub steps: String,
    pub include_diagnostics: bool,
    pub show_preview: bool,
    pub loading_diag: bool,
    pub cached_diag: Option<DiagnosticSnapshot>,
    pub feedback: String,
    cached_preview_key: u64,
    cached_preview_md: String,
    diag_revision: u64,
}

impl Default for BugReportUiState {
    fn default() -> Self {
        Self {
            category: BugCategory::AudioMixer,
            title: String::new(),
            description: String::new(),
            steps: String::new(),
            include_diagnostics: true,
            show_preview: false,
            loading_diag: false,
            cached_diag: None,
            feedback: String::new(),
            cached_preview_key: 0,
            cached_preview_md: String::new(),
            diag_revision: 0,
        }
    }
}

impl BugReportUiState {
    pub fn set_diagnostics(&mut self, diag: DiagnosticSnapshot) {
        self.cached_diag = Some(diag);
        self.loading_diag = false;
        self.diag_revision = self.diag_revision.wrapping_add(1);
    }

    fn preview_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.category.label().hash(&mut h);
        self.description.hash(&mut h);
        self.steps.hash(&mut h);
        self.include_diagnostics.hash(&mut h);
        self.diag_revision.hash(&mut h);
        h.finish()
    }
}

fn percent_encode_len_char(ch: char) -> usize {
    let mut buf = [0u8; 4];
    let s = ch.encode_utf8(&mut buf);
    s.as_bytes()
        .iter()
        .map(|&b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                1
            } else {
                3
            }
        })
        .sum()
}

fn percent_encode_len(s: &str) -> usize {
    s.chars().map(percent_encode_len_char).sum()
}

/// Safely truncates GitHub Markdown to fit within `max_encoded_bytes` while closing any open
/// triple-backtick code fences and `<details>` blocks so GitHub renders the issue cleanly.
pub fn truncate_markdown_for_url(markdown: &str, max_encoded_bytes: usize) -> (String, bool) {
    if percent_encode_len(markdown) <= max_encoded_bytes {
        return (markdown.to_string(), false);
    }
    let note = "\n\n_(Diagnostics truncated for URL length — full report copied to clipboard, press Ctrl+V here if needed.)_";
    // Reserve space for closing ```, </details>, and notice.
    let closing_reserve = percent_encode_len("\n```\n</details>") + percent_encode_len(note) + 16;
    let budget = max_encoded_bytes.saturating_sub(closing_reserve);

    let mut out = String::new();
    let mut enc_len = 0usize;
    for ch in markdown.chars() {
        let clen = percent_encode_len_char(ch);
        if enc_len + clen > budget {
            break;
        }
        out.push(ch);
        enc_len += clen;
    }

    // Close any unclosed ``` fenced code block
    let fence_count = out.matches("```").count();
    if fence_count % 2 == 1 {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("```\n");
    }

    // Close any unclosed <details> tags
    let open_details = out.matches("<details>").count();
    let close_details = out.matches("</details>").count();
    for _ in close_details..open_details {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("</details>\n");
    }

    out.push_str(note);
    (out, true)
}

/// Builds a pre-filled GitHub issue URL with clean fence/tag-preserving truncation.
pub fn build_safe_github_issue_url(
    repo: &str,
    category: &str,
    title: &str,
    markdown_body: &str,
) -> (String, bool) {
    const MAX_URL_LEN: usize = 2000;
    let clean_title = title.trim();
    let full_title = if clean_title.is_empty() {
        format!("[{category}] Bug report")
    } else if clean_title.starts_with('[') {
        clean_title.to_string()
    } else {
        format!("[{category}] {clean_title}")
    };
    let base_len = format!("https://github.com/{repo}/issues/new?labels=bug&title=&body=").len()
        + percent_encode_len(&full_title);
    let body_budget = MAX_URL_LEN.saturating_sub(base_len);
    let (safe_body, pre_truncated) = truncate_markdown_for_url(markdown_body, body_budget);
    let (url, inner_truncated) = build_github_issue_url(repo, category, title, &safe_body);
    (url, pre_truncated || inner_truncated)
}

pub enum BugReportAction {
    RefreshDiagnostics,
    OpenGitHubIssue {
        url: String,
        full_markdown: String,
        truncated: bool,
    },
    CopyMarkdown(String),
}

pub fn render_bug_report_modal(
    ctx: &egui::Context,
    open: &mut bool,
    state: &mut BugReportUiState,
) -> Vec<BugReportAction> {
    let mut actions = Vec::new();
    if !*open {
        return actions;
    }

    if modal_escape_pressed(ctx) {
        *open = false;
        return actions;
    }

    let backdrop_clicked = draw_modal_backdrop(ctx, "bug_report_backdrop");
    let screen = ctx.screen_rect();
    let win_w = (screen.width() - 48.0).clamp(380.0, 560.0);
    let win_h = (screen.height() - 64.0).clamp(340.0, 560.0);

    let win_resp = egui::Window::new("Report a Bug")
        .open(open)
        .resizable(false)
        .collapsible(false)
        .fixed_size([win_w, win_h])
        .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .frame(
            egui::Frame::window(&ctx.style())
                .fill(BG_CARD)
                .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(14))
                .inner_margin(egui::Margin::same(16)),
        )
        .show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                // Header info
                ui.label(
                    RichText::new(
                        "Found a bug or glitch? Fill in the details below and click Send on GitHub — your browser will open a pre-filled issue on JIMPEE's GitHub so we can fix it quickly.",
                    )
                    .size(11.5)
                    .color(TEXT_SECONDARY),
                );
                ui.add_space(10.0);

                // 1. Category & Title Card
                apple_card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());

                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("Category")
                                .strong()
                                .size(12.0)
                                .color(TEXT_PRIMARY),
                        );
                        ui.add_space(6.0);
                        for cat in BugCategory::ALL {
                            let selected = state.category == cat;
                            let btn = egui::Button::new(
                                RichText::new(cat.label()).size(11.2).color(if selected {
                                    Color32::WHITE
                                } else {
                                    TEXT_SECONDARY
                                }),
                            )
                            .fill(if selected { ACCENT_BLUE } else { BG_WELL })
                            .stroke(Stroke::new(
                                1.0_f32,
                                if selected {
                                    ACCENT_BLUE
                                } else {
                                    BORDER_HAIRLINE
                                },
                            ))
                            .corner_radius(CornerRadius::same(7));
                            if ui.add(btn).clicked() {
                                state.category = cat;
                            }
                        }
                    });

                    ui.add_space(10.0);
                    ui.label(
                        RichText::new("Short Summary")
                            .strong()
                            .size(12.0)
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(3.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut state.title)
                            .hint_text("e.g. Mic gate closes too early on Discord")
                            .desired_width(f32::INFINITY),
                    );

                    ui.add_space(10.0);
                    ui.label(
                        RichText::new("What happened?")
                            .strong()
                            .size(12.0)
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(3.0);
                    ui.add(
                        egui::TextEdit::multiline(&mut state.description)
                            .hint_text("Describe the bug, what you expected to happen, and when it started...")
                            .desired_rows(4)
                            .desired_width(f32::INFINITY),
                    );

                    ui.add_space(10.0);
                    ui.label(
                        RichText::new("Steps to reproduce (optional)")
                            .strong()
                            .size(12.0)
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(3.0);
                    ui.add(
                        egui::TextEdit::multiline(&mut state.steps)
                            .hint_text("1. Open Clips tab\n2. Click Save Clip\n3. ...")
                            .desired_rows(2)
                            .desired_width(f32::INFINITY),
                    );
                });

                ui.add_space(10.0);

                // 2. Sanitized Diagnostics Card
                apple_card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Attach System & Audio Diagnostics")
                                .strong()
                                .size(12.5)
                                .color(TEXT_PRIMARY),
                        );
                        help_tip(
                            ui,
                            "Includes JIMPEE version, Windows build, GPU encoder, audio device names, Direct Mic APO status, and recent APO logs. Passwords, cookies, tokens, and your Windows username are NEVER included.",
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            apple_toggle(ui, &mut state.include_diagnostics, true);
                        });
                    });

                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "Private data protected: zero passwords, zero cookies, Windows username automatically redacted.",
                        )
                        .size(10.8)
                        .color(TEXT_MUTED),
                    );

                    if state.include_diagnostics {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            let toggle_lbl = if state.show_preview {
                                "Hide Preview"
                            } else {
                                "Preview Attached Diagnostics"
                            };
                            if ui.button(toggle_lbl).clicked() {
                                state.show_preview = !state.show_preview;
                            }
                            if ui
                                .add_enabled(
                                    !state.loading_diag,
                                    egui::Button::new(if state.loading_diag {
                                        "Collecting..."
                                    } else {
                                        "Refresh"
                                    }),
                                )
                                .clicked()
                            {
                                actions.push(BugReportAction::RefreshDiagnostics);
                            }
                        });

                        if state.show_preview {
                            ui.add_space(6.0);
                            let key = state.preview_key();
                            if state.cached_preview_key != key || state.cached_preview_md.is_empty()
                            {
                                state.cached_preview_md = format_github_issue_markdown(
                                    state.category.label(),
                                    &state.description,
                                    &state.steps,
                                    state.cached_diag.as_ref(),
                                );
                                state.cached_preview_key = key;
                            }
                            egui::Frame::new()
                                .fill(BG_WELL)
                                .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(egui::Margin::same(8))
                                .show(ui, |ui| {
                                    egui::ScrollArea::vertical()
                                        .max_height(150.0)
                                        .show(ui, |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&state.cached_preview_md)
                                                        .monospace()
                                                        .size(10.5)
                                                        .color(TEXT_SECONDARY),
                                                )
                                                .wrap(),
                                            );
                                        });
                                });
                        }
                    }
                });

                ui.add_space(12.0);

                // 3. Action Buttons (format markdown lazily only on click)
                let build_md = |st: &BugReportUiState| -> String {
                    let diag_ref = if st.include_diagnostics {
                        st.cached_diag.as_ref()
                    } else {
                        None
                    };
                    format_github_issue_markdown(
                        st.category.label(),
                        &st.description,
                        &st.steps,
                        diag_ref,
                    )
                };

                ui.horizontal_wrapped(|ui| {
                    let send_btn = egui::Button::new(
                        RichText::new("Send on GitHub")
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(ACCENT_BLUE)
                    .corner_radius(CornerRadius::same(8))
                    .min_size(vec2(140.0, 32.0));

                    if ui.add(send_btn).clicked() {
                        let full_markdown = build_md(state);
                        let (url, truncated) = build_safe_github_issue_url(
                            GITHUB_REPO,
                            state.category.label(),
                            &state.title,
                            &full_markdown,
                        );
                        actions.push(BugReportAction::OpenGitHubIssue {
                            url,
                            full_markdown,
                            truncated,
                        });
                    }

                    let copy_btn = egui::Button::new(
                        RichText::new("Copy Diagnostic Report").color(TEXT_PRIMARY),
                    )
                    .fill(BG_WELL)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(8))
                    .min_size(vec2(155.0, 32.0));

                    if ui.add(copy_btn).clicked() {
                        actions.push(BugReportAction::CopyMarkdown(build_md(state)));
                    }
                });

                if !state.feedback.is_empty() {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(&state.feedback)
                            .size(11.2)
                            .color(ACCENT_CYAN),
                    );
                }
            });
        });

    if let Some(ir) = win_resp {
        ctx.move_to_top(ir.response.layer_id);
    }
    if backdrop_clicked && !ctx.memory(|m| m.any_popup_open()) {
        *open = false;
    }

    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_truncation_closes_open_code_fences_and_details_tags() {
        let md = format!(
            "### Description\nCrash on startup\n\n<details>\n<summary>Logs</summary>\n\n```\n{}\n```\n</details>\n",
            "log line with details\n".repeat(120)
        );
        let (trimmed, was_trunc) = truncate_markdown_for_url(&md, 600);
        assert!(was_trunc);
        assert_eq!(
            trimmed.matches("```").count() % 2,
            0,
            "unclosed code fence: {trimmed}"
        );
        assert_eq!(
            trimmed.matches("<details>").count(),
            trimmed.matches("</details>").count(),
            "unclosed <details> tag: {trimmed}"
        );

        let (url, url_trunc) =
            build_safe_github_issue_url("iicefreeeze/JIMPEE", "Clips", "Freeze", &md);
        assert!(url_trunc);
        assert!(url.len() <= 2100);
        assert!(url.contains("%3C%2Fdetails%3E"));
    }
}
