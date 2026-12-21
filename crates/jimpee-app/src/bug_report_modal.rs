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
    pub cached_diag: Option<DiagnosticSnapshot>,
    pub feedback: String,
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
            cached_diag: None,
            feedback: String::new(),
        }
    }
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

    egui::Window::new("Report a Bug")
        .open(open)
        .resizable(true)
        .collapsible(false)
        .default_width(560.0)
        .default_height(580.0)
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
                            if ui.button("Refresh").clicked() {
                                actions.push(BugReportAction::RefreshDiagnostics);
                            }
                        });

                        if state.show_preview {
                            ui.add_space(6.0);
                            let preview = format_github_issue_markdown(
                                state.category.label(),
                                &state.description,
                                &state.steps,
                                state.cached_diag.as_ref(),
                            );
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
                                                    RichText::new(preview)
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

                // 3. Action Buttons
                let diag_ref = if state.include_diagnostics {
                    state.cached_diag.as_ref()
                } else {
                    None
                };
                let full_markdown = format_github_issue_markdown(
                    state.category.label(),
                    &state.description,
                    &state.steps,
                    diag_ref,
                );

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
                        let (url, truncated) = build_github_issue_url(
                            GITHUB_REPO,
                            state.category.label(),
                            &state.title,
                            &full_markdown,
                        );
                        actions.push(BugReportAction::OpenGitHubIssue {
                            url,
                            full_markdown: full_markdown.clone(),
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
                        actions.push(BugReportAction::CopyMarkdown(full_markdown));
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

    actions
}
