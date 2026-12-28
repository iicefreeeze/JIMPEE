use crate::clips::{
    current_clips_pipeline_summary, detect_gpu_encoder_for_codec_and_pref,
    detected_gpu_adapter_name,
};
use crate::com::{program_data_dir, system32_binary};
use crate::updater::{is_allowed_github_url, CURRENT_VERSION};
use audio_core::{AudioDeviceInfo, DeviceFlow, DriverStatus, JimpeeConfig, MicApoStatus};
use serde::Serialize;
use serde_json::Value;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_LOG_TAIL_BYTES: u64 = 64 * 1024;
const MAX_DIRECT_DIAGNOSTICS_BYTES: usize = 18_000;

/// Default Cloudflare Worker endpoint for anonymous, zero-login bug reports.
/// Set this to your deployed Worker URL (e.g. `"https://jimpee-bug-report.<subdomain>.workers.dev/report"`)
/// or provide `JIMPEE_BUG_REPORT_ENDPOINT` at compile time (GitHub Actions release variable)
/// or runtime (for local `wrangler dev` testing).
pub const DEFAULT_BUG_REPORT_ENDPOINT: &str =
    "https://jimpee-bug-report.iicefreeeze.workers.dev/report";

/// JSON payload sent from JIMPEE to the Cloudflare Worker bug-report relay.
#[derive(Debug, Clone, Serialize)]
pub struct BugReportPayload {
    pub category: String,
    pub title: String,
    pub description: String,
    pub steps: String,
    pub contact: String,
    pub app_version: String,
    pub diagnostics_markdown: Option<String>,
    /// Honeypot field (always empty from genuine JIMPEE clients).
    pub website: String,
}

/// Result of attempting a direct, login-free in-app bug report submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BugReportSubmitResult {
    Submitted {
        issue_number: Option<u64>,
        issue_url: Option<String>,
    },
    NotConfigured,
    RateLimited(String),
    Error(String),
}

/// Safe, sanitized system & app diagnostic report for GitHub Issues.
/// Never includes passwords, cookies, API tokens, or local user paths.
#[derive(Debug, Clone, Default)]
pub struct DiagnosticSnapshot {
    pub app_version: String,
    pub os_info: String,
    pub gpu_encoder: String,
    pub apo_summary: String,
    pub driver_summary: String,
    pub devices_summary: Vec<String>,
    pub config_summary: String,
    pub recent_logs: String,
}

/// Collects non-private diagnostic information about the local Windows system and JIMPEE state.
pub fn collect_diagnostics(
    cfg: &JimpeeConfig,
    devices: &[AudioDeviceInfo],
    driver_status: &DriverStatus,
    apo_status: &MicApoStatus,
) -> DiagnosticSnapshot {
    let os_info = query_windows_version_summary();
    let gpu_enc = detect_gpu_encoder_for_codec_and_pref(
        &cfg.clips.video_codec,
        &cfg.clips.encoder_preference,
    );
    let adapter = detected_gpu_adapter_name();
    let pipeline = current_clips_pipeline_summary();
    let mut gpu_parts = vec![format!("{} (codec: {})", gpu_enc.label, gpu_enc.codec)];
    if !adapter.is_empty() {
        gpu_parts.push(format!("adapter: {adapter}"));
    }
    if let Some(pipe) = pipeline {
        gpu_parts.push(format!("pipeline: {pipe}"));
    }
    let gpu_encoder = gpu_parts.join(" · ");

    let apo_guid = apo_status
        .attached_device_id
        .as_deref()
        .map(extract_device_guid_only)
        .unwrap_or_else(|| "none".to_string());
    let apo_summary = format!(
        "installed={}, active_live={}, attached_guid={}, auto_reattach_at_boot={}",
        apo_status.installed, apo_status.active_live, apo_guid, cfg.auto_reattach_mic_apo
    );

    let driver_summary = format!(
        "family={}, virtual_mapped={}/5, missing={}",
        driver_status.detected_driver_family,
        driver_status.mapped_endpoints.len(),
        driver_status.missing_channels.len()
    );

    let devices_summary: Vec<String> = devices
        .iter()
        .take(16)
        .map(|d| {
            let flow = match d.flow {
                DeviceFlow::Render => "OUT",
                DeviceFlow::Capture => "IN",
            };
            let flags = match (d.is_default, d.is_virtual) {
                (true, true) => " [default, virtual]",
                (true, false) => " [default]",
                (false, true) => " [virtual]",
                (false, false) => "",
            };
            format!("[{flow}] {}{flags}", redact_usernames(&d.name))
        })
        .collect();

    let config_summary = format_config_summary(cfg);

    let recent_logs = collect_recent_logs();

    DiagnosticSnapshot {
        app_version: format!("v{CURRENT_VERSION} ({})", std::env::consts::ARCH),
        os_info,
        gpu_encoder,
        apo_summary,
        driver_summary,
        devices_summary,
        config_summary,
        recent_logs,
    }
}

fn format_config_summary(cfg: &JimpeeConfig) -> String {
    let mic_ai = &cfg.mic_dsp.ai_noise_cancel;
    format!(
        "streamer_mode={}, hotkeys={}, minimize_to_tray={}, mic_ai=(enabled={}, model={:?}, strength={:.2}), mic_gate=(enabled={}, thr={:.1}dB), soundboard=(clips={}, normalize={}, overlap={}, monitor={}), clips=(enabled={}, {}s, {}fps, {}p, quality={}, video_codec={}, enc_pref={}, separate_audio_tracks={}, auto_detect_game={}, replay_mode={:?}, replay_storage={:?})",
        cfg.streamer_mode.enabled,
        cfg.hotkeys.enabled,
        cfg.minimize_to_tray,
        mic_ai.enabled,
        mic_ai.model,
        mic_ai.strength,
        cfg.mic_dsp.noise_gate.enabled,
        cfg.mic_dsp.noise_gate.threshold_db,
        cfg.soundboard.clips.len(),
        cfg.soundboard.normalize_volume,
        cfg.soundboard.overlap_sounds,
        cfg.soundboard.monitor_enabled,
        cfg.clips.enabled,
        cfg.clips.buffer_seconds,
        cfg.clips.fps,
        cfg.clips.max_height,
        cfg.clips.quality,
        cfg.clips.video_codec,
        cfg.clips.encoder_preference,
        cfg.clips.separate_audio_tracks,
        cfg.clips.auto_detect_game,
        cfg.clips.replay_mode,
        cfg.clips.replay_storage,
    )
}

fn sanitize_code_fence_text(s: &str) -> String {
    s.replace("```", "` ` `")
}

/// Formats only the sanitized System & Audio Diagnostics Markdown section.
pub fn format_diagnostics_section_markdown(d: &DiagnosticSnapshot) -> String {
    let mut out = String::with_capacity(1536);
    out.push_str("### System & Audio Diagnostics\n");
    out.push_str(&format!("- **JIMPEE:** {}\n", d.app_version));
    out.push_str(&format!("- **OS:** {}\n", d.os_info));
    out.push_str(&format!("- **GPU Encoder:** {}\n", d.gpu_encoder));
    out.push_str(&format!("- **Direct Mic APO:** {}\n", d.apo_summary));
    out.push_str(&format!("- **Virtual Driver:** {}\n", d.driver_summary));
    out.push_str(&format!("- **Config Summary:** `{}`\n", d.config_summary));

    if !d.devices_summary.is_empty() {
        out.push_str("\n<details>\n<summary>Audio Devices</summary>\n\n```\n");
        for dev in &d.devices_summary {
            out.push_str(&sanitize_code_fence_text(dev));
            out.push('\n');
        }
        out.push_str("```\n</details>\n");
    }

    if !d.recent_logs.trim().is_empty() {
        out.push_str("\n<details>\n<summary>Recent APO / Diagnostic Logs</summary>\n\n```\n");
        out.push_str(&sanitize_code_fence_text(d.recent_logs.trim()));
        out.push_str("\n```\n</details>\n");
    }

    out
}

/// Formats a clean GitHub-flavored Markdown issue body (with optional reporter contact).
pub fn format_bug_report_markdown(
    category: &str,
    description: &str,
    steps: &str,
    contact: &str,
    diag: Option<&DiagnosticSnapshot>,
) -> String {
    let mut out = String::with_capacity(2048);
    out.push_str(&format!("### Category\n{category}\n\n"));

    let desc = description.trim();
    out.push_str("### Description\n");
    if desc.is_empty() {
        out.push_str("_No description provided._\n\n");
    } else {
        out.push_str(desc);
        out.push_str("\n\n");
    }

    let st = steps.trim();
    if !st.is_empty() {
        out.push_str("### Steps to Reproduce\n");
        out.push_str(st);
        out.push_str("\n\n");
    }

    let ct = contact.trim();
    if !ct.is_empty() {
        out.push_str("### Reporter Contact (optional)\n");
        out.push_str(ct);
        out.push_str("\n\n");
    }

    if let Some(d) = diag {
        out.push_str(&format_diagnostics_section_markdown(d));
    }

    out
}

/// Formats a clean GitHub-flavored Markdown issue body.
pub fn format_github_issue_markdown(
    category: &str,
    description: &str,
    steps: &str,
    diag: Option<&DiagnosticSnapshot>,
) -> String {
    format_bug_report_markdown(category, description, steps, "", diag)
}

pub(crate) fn is_local_dev_http_endpoint(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let lower = authority.to_ascii_lowercase();
    lower == "127.0.0.1"
        || lower.starts_with("127.0.0.1:")
        || lower == "localhost"
        || lower.starts_with("localhost:")
}

pub(crate) fn is_valid_bug_report_endpoint(url: &str, allow_local_http: bool) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return false;
    }
    if trimmed
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7F || matches!(b, b'\'' | b'"' | b'`' | b'\\' | b'<' | b'>'))
    {
        return false;
    }

    let rest = if let Some(r) = trimmed.strip_prefix("https://") {
        r
    } else if allow_local_http && is_local_dev_http_endpoint(trimmed) {
        &trimmed["http://".len()..]
    } else {
        return false;
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    !(authority.is_empty() || authority.starts_with('.') || authority.contains('@'))
}

/// Resolves the active bug-report relay endpoint.
/// Priority:
/// 1. Runtime env `JIMPEE_BUG_REPORT_ENDPOINT` (allows `http://127.0.0.1` / `localhost` for local testing)
/// 2. Compile-time env `JIMPEE_BUG_REPORT_ENDPOINT` (strictly `https://`)
/// 3. `DEFAULT_BUG_REPORT_ENDPOINT` (strictly `https://`)
pub fn resolve_bug_report_endpoint() -> Option<String> {
    if let Ok(raw) = std::env::var("JIMPEE_BUG_REPORT_ENDPOINT") {
        let trimmed = raw.trim();
        if is_valid_bug_report_endpoint(trimmed, true) {
            return Some(trimmed.to_string());
        }
    }
    if let Some(raw) = option_env!("JIMPEE_BUG_REPORT_ENDPOINT") {
        let trimmed = raw.trim();
        if is_valid_bug_report_endpoint(trimmed, false) {
            return Some(trimmed.to_string());
        }
    }
    let trimmed = DEFAULT_BUG_REPORT_ENDPOINT.trim();
    if is_valid_bug_report_endpoint(trimmed, false) {
        return Some(trimmed.to_string());
    }
    None
}

/// Returns true if a direct, login-free bug report relay endpoint is configured.
pub fn is_bug_report_relay_configured() -> bool {
    resolve_bug_report_endpoint().is_some()
}

fn truncate_markdown_bytes(markdown: &str, max_bytes: usize) -> String {
    if markdown.len() <= max_bytes {
        return markdown.to_string();
    }
    let note = "\n\n_(Diagnostics truncated to fit relay payload limit.)_";
    let reserve = "\n```\n</details>".len() + note.len() + 16;
    let budget = max_bytes.saturating_sub(reserve);

    let mut cut = 0usize;
    for (idx, ch) in markdown.char_indices() {
        let end = idx + ch.len_utf8();
        if end > budget {
            break;
        }
        cut = end;
    }

    let mut out = markdown[..cut].to_string();
    if out.matches("```").count() % 2 == 1 {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("```\n");
    }
    let open_details = out.matches("<details>").count();
    let close_details = out.matches("</details>").count();
    for _ in close_details..open_details {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("</details>\n");
    }
    out.push_str(note);
    out
}

pub(crate) fn parse_bug_report_http_response(http_code: &str, body: &str) -> BugReportSubmitResult {
    let parsed: Option<Value> = serde_json::from_str(body.trim()).ok();
    let api_error = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    match http_code {
        "200" | "201" | "202" => {
            let issue_number = parsed
                .as_ref()
                .and_then(|v| v.get("issue_number"))
                .and_then(|v| v.as_u64());
            let issue_url = parsed
                .as_ref()
                .and_then(|v| v.get("issue_url"))
                .and_then(|v| v.as_str())
                .filter(|u| is_allowed_github_url(u))
                .map(ToString::to_string);
            BugReportSubmitResult::Submitted {
                issue_number,
                issue_url,
            }
        }
        "429" => BugReportSubmitResult::RateLimited(api_error.unwrap_or_else(|| {
            "Too many bug reports sent recently. Please wait a minute and try again.".into()
        })),
        "503" => BugReportSubmitResult::Error(api_error.unwrap_or_else(|| {
            "Bug report relay is temporarily unavailable. You can copy the report or open GitHub instead.".into()
        })),
        other => BugReportSubmitResult::Error(api_error.unwrap_or_else(|| {
            format!("Bug report relay returned HTTP {other}. You can copy the report or try again.")
        })),
    }
}

/// Submits a bug report directly to the configured relay endpoint (zero user login required).
pub fn submit_bug_report_default(payload: &BugReportPayload) -> BugReportSubmitResult {
    let Some(endpoint) = resolve_bug_report_endpoint() else {
        return BugReportSubmitResult::NotConfigured;
    };
    submit_bug_report(&endpoint, payload)
}

/// Submits a bug report directly to `endpoint` via `curl.exe` over stdin (no CLI length limits or arg leakage).
pub fn submit_bug_report(endpoint: &str, payload: &BugReportPayload) -> BugReportSubmitResult {
    let is_local = is_local_dev_http_endpoint(endpoint);
    if !is_valid_bug_report_endpoint(endpoint, is_local) {
        return BugReportSubmitResult::Error("Invalid bug report endpoint URL.".into());
    }

    let mut clean_payload = payload.clone();
    clean_payload.website.clear();
    if let Some(diag) = clean_payload.diagnostics_markdown.take() {
        clean_payload.diagnostics_markdown =
            Some(truncate_markdown_bytes(&diag, MAX_DIRECT_DIAGNOSTICS_BYTES));
    }

    let json_bytes = match serde_json::to_vec(&clean_payload) {
        Ok(b) => b,
        Err(e) => return BugReportSubmitResult::Error(format!("Failed to serialize report: {e}")),
    };

    let mut cmd = Command::new(system32_binary("curl.exe"));
    if is_local {
        cmd.args(["--proto", "=http"]);
    } else {
        cmd.args(["--proto", "=https", "--tlsv1.2"]);
    }
    cmd.args([
        "-sS",
        "--connect-timeout",
        "8",
        "--max-time",
        "20",
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
        "-H",
        "Accept: application/json",
        "-H",
        "X-Jimpee-Client: jimpee-desktop",
        "-H",
        &format!("User-Agent: JIMPEE-BugReport/{CURRENT_VERSION}"),
    ]);

    if let Some(shared_key) = option_env!("JIMPEE_BUG_REPORT_KEY") {
        let trimmed_key = shared_key.trim();
        if !trimmed_key.is_empty() {
            cmd.args(["-H", &format!("X-Jimpee-Key: {trimmed_key}")]);
        }
    }

    cmd.args([
        "--data-binary",
        "@-",
        "-w",
        "\nJIMPEE_HTTP:%{http_code}",
        endpoint,
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return BugReportSubmitResult::Error(format!("Could not launch curl.exe: {e}")),
    };

    if let Some(mut stdin) = child.stdin.take() {
        if let Err(e) = stdin.write_all(&json_bytes) {
            let _ = child.kill();
            let _ = child.wait();
            return BugReportSubmitResult::Error(format!("Failed sending report payload: {e}"));
        }
    }

    let out = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => {
            return BugReportSubmitResult::Error(format!(
                "Failed waiting for bug report response: {e}"
            ))
        }
    };

    if !out.status.success() {
        return BugReportSubmitResult::Error(
            "Unable to reach the bug report server (check your internet connection). You can copy the report instead.".into(),
        );
    }

    let text = String::from_utf8_lossy(&out.stdout);
    let (body, code) = match text.rsplit_once("\nJIMPEE_HTTP:") {
        Some((b, c)) => (b, c.trim()),
        None => (text.as_ref(), "200"),
    };

    parse_bug_report_http_response(code, body)
}

/// Builds a pre-filled `https://github.com/<repo>/issues/new?...` URL.
/// Returns `(url, was_truncated)`. If the body is too long for a browser URL,
/// the body is safely truncated and `was_truncated = true` so the caller can also copy the full
/// markdown report to the clipboard.
pub fn build_github_issue_url(
    repo: &str,
    category: &str,
    title: &str,
    markdown_body: &str,
) -> (String, bool) {
    let clean_title = title.trim();
    let full_title = if clean_title.is_empty() {
        format!("[{category}] Bug report")
    } else if clean_title.starts_with('[') {
        clean_title.to_string()
    } else {
        format!("[{category}] {clean_title}")
    };

    let enc_title = percent_encode(&full_title);
    let base = format!("https://github.com/{repo}/issues/new?labels=bug&title={enc_title}&body=");

    const MAX_URL_LEN: usize = 2000;
    let enc_body = percent_encode(markdown_body);
    if base.len() + enc_body.len() <= MAX_URL_LEN {
        return (format!("{base}{enc_body}"), false);
    }

    // Truncate markdown cleanly by UTF-8 char boundary and append notice
    let note = "\n\n_(Diagnostics truncated for URL length — full report copied to clipboard, press Ctrl+V here if needed.)_";
    let mut trimmed = String::new();
    let budget = MAX_URL_LEN.saturating_sub(base.len() + percent_encode(note).len() + 32);
    let mut encoded_so_far = 0usize;
    for ch in markdown_body.chars() {
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        let enc_len = percent_encode(s).len();
        if encoded_so_far + enc_len > budget {
            break;
        }
        trimmed.push(ch);
        encoded_so_far += enc_len;
    }
    trimmed.push_str(note);
    (format!("{base}{}", percent_encode(&trimmed)), true)
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + input.len() / 4);
    for &b in input.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else if b == b' ' {
            out.push_str("%20");
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn extract_device_guid_only(device_id: &str) -> String {
    if let Some(start) = device_id.rfind('{') {
        if let Some(end) = device_id[start..].find('}') {
            return device_id[start..=start + end].to_string();
        }
    }
    "present".to_string()
}

/// Case-insensitive substring replacement operating safely on UTF-8 char boundaries.
/// When `word_bounded` is true, only replaces matches whose adjacent characters are not
/// alphanumeric (prevents short usernames like `"ad"` or `"ed"` from mangling words like `"audio"`).
fn replace_case_insensitive(
    input: &str,
    needle: &str,
    replacement: &str,
    word_bounded: bool,
) -> String {
    if needle.is_empty() || input.is_empty() {
        return input.to_string();
    }
    let needle_chars: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if needle_chars.is_empty() {
        return input.to_string();
    }

    let chars: Vec<(usize, char)> = input.char_indices().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < chars.len() {
        let mut matched_end = None;
        let mut ci = i;
        let mut ni = 0usize;
        while ci < chars.len() && ni < needle_chars.len() {
            let mut lower_iter = chars[ci].1.to_lowercase();
            let mut ok = true;
            for lc in &mut lower_iter {
                if ni >= needle_chars.len() || lc != needle_chars[ni] {
                    ok = false;
                    break;
                }
                ni += 1;
            }
            if !ok {
                break;
            }
            ci += 1;
            if ni == needle_chars.len() {
                matched_end = Some(ci);
                break;
            }
        }

        if let Some(end_idx) = matched_end {
            let left_ok = !word_bounded || i == 0 || !chars[i - 1].1.is_alphanumeric();
            let right_ok =
                !word_bounded || end_idx >= chars.len() || !chars[end_idx].1.is_alphanumeric();
            if left_ok && right_ok {
                out.push_str(replacement);
                i = end_idx;
                continue;
            }
        }

        out.push(chars[i].1);
        i += 1;
    }

    out
}

pub(crate) fn redact_pii_with(
    input: &str,
    username: Option<&str>,
    userprofile: Option<&str>,
    computername: Option<&str>,
) -> String {
    let mut out = input.to_string();

    if let Some(profile) = userprofile.map(str::trim).filter(|s| s.len() >= 4) {
        let slash_profile = profile.replace('\\', "/");
        out = replace_case_insensitive(&out, profile, r"C:\Users\<USER>", false);
        if slash_profile != profile {
            out = replace_case_insensitive(&out, &slash_profile, "C:/Users/<USER>", false);
        }
        if let Some(leaf) = Path::new(profile).file_name().and_then(|s| s.to_str()) {
            let leaf = leaf.trim();
            if leaf.len() >= 2 {
                out = replace_case_insensitive(
                    &out,
                    &format!(r"\Users\{leaf}"),
                    r"\Users\<USER>",
                    false,
                );
                out = replace_case_insensitive(
                    &out,
                    &format!("/Users/{leaf}"),
                    "/Users/<USER>",
                    false,
                );
                out = replace_case_insensitive(&out, leaf, "<USER>", leaf.len() < 4);
            }
        }
    }

    if let Some(user) = username.map(str::trim).filter(|s| s.len() >= 2) {
        out = replace_case_insensitive(&out, &format!(r"\Users\{user}"), r"\Users\<USER>", false);
        out = replace_case_insensitive(&out, &format!("/Users/{user}"), "/Users/<USER>", false);
        out = replace_case_insensitive(&out, user, "<USER>", user.len() < 4);
    }

    if let Some(host) = computername.map(str::trim).filter(|s| s.len() >= 3) {
        out = replace_case_insensitive(&out, host, "<HOST>", host.len() < 5);
    }

    out
}

/// Replaces the current Windows username, profile folder, and computer name case-insensitively
/// so diagnostic logs never leak personal folder or machine names.
pub fn redact_usernames(input: &str) -> String {
    let user = std::env::var("USERNAME").ok();
    let profile = std::env::var("USERPROFILE").ok();
    let host = std::env::var("COMPUTERNAME").ok();
    redact_pii_with(input, user.as_deref(), profile.as_deref(), host.as_deref())
}

/// Reads at most the tail `max_bytes` of a file safely without loading huge logs into memory.
pub(crate) fn read_tail_lossy(path: &Path, max_bytes: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut buf = Vec::with_capacity((len - start).min(max_bytes) as usize);
    file.read_to_end(&mut buf).ok()?;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if start > 0 {
        // Drop potentially partial first line when seeking mid-file
        if let Some(nl) = text.find('\n') {
            text = text[nl + 1..].to_string();
        }
    }
    Some(text)
}

fn collect_recent_logs() -> String {
    let mut combined = String::new();
    let data_dir = program_data_dir().join("JIMPEE");
    let candidates = [
        (
            "apo_install_diag.log",
            data_dir.join("apo_install_diag.log"),
        ),
        ("apo_trace.log", data_dir.join("apo_trace.log")),
    ];

    for (label, path) in candidates {
        if let Some(content) = read_tail_lossy(&path, MAX_LOG_TAIL_BYTES) {
            let lines: Vec<&str> = content.lines().collect();
            let start = lines.len().saturating_sub(20);
            if !lines[start..].is_empty() {
                combined.push_str(&format!(
                    "--- {label} (last {} lines) ---\n",
                    lines.len() - start
                ));
                for line in &lines[start..] {
                    combined.push_str(&redact_usernames(line));
                    combined.push('\n');
                }
            }
        }
    }

    combined
}

fn query_windows_version_summary() -> String {
    #[cfg(not(windows))]
    {
        format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH)
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let out = Command::new(system32_binary("reg.exe"))
            .args([
                "query",
                r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();

        if let Ok(res) = out {
            if res.status.success() {
                let text = String::from_utf8_lossy(&res.stdout);
                let mut product = String::new();
                let mut display_ver = String::new();
                let mut build = String::new();
                let mut ubr = String::new();

                for line in text.lines() {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 3 {
                        match parts[0] {
                            "ProductName" => product = parts[2..].join(" "),
                            "DisplayVersion" => display_ver = parts[2..].join(" "),
                            "CurrentBuildNumber" | "CurrentBuild" if build.is_empty() => {
                                build = parts[2..].join(" ");
                            }
                            "UBR" => {
                                if let Some(hex) = parts[2].strip_prefix("0x") {
                                    if let Ok(v) = u32::from_str_radix(hex, 16) {
                                        ubr = v.to_string();
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }

                // Windows 11 still reports "Windows 10" in ProductName; builds >= 22000 are Windows 11.
                if let Ok(bnum) = build.parse::<u32>() {
                    if bnum >= 22000 && product.contains("Windows 10") {
                        product = product.replace("Windows 10", "Windows 11");
                    }
                }

                let mut summary = if product.is_empty() {
                    "Windows".to_string()
                } else {
                    product
                };
                if !display_ver.is_empty() {
                    summary.push_str(&format!(" {display_ver}"));
                }
                if !build.is_empty() {
                    if ubr.is_empty() {
                        summary.push_str(&format!(" (Build {build})"));
                    } else {
                        summary.push_str(&format!(" (Build {build}.{ubr})"));
                    }
                }
                return summary;
            }
        }

        format!("Windows ({})", std::env::consts::ARCH)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_issue_url_encodes_and_truncates_safely() {
        let (url, truncated) = build_github_issue_url(
            "iicefreeeze/JIMPEE",
            "Mic / AI Noise",
            "Crackling on Focusrite",
            "Short body with spaces & symbols = ok",
        );
        assert!(!truncated);
        assert!(
            url.starts_with("https://github.com/iicefreeeze/JIMPEE/issues/new?labels=bug&title=")
        );
        assert!(url.contains("%5BMic%20%2F%20AI%20Noise%5D"));

        let huge_body = "A".repeat(12_000);
        let (long_url, was_trunc) =
            build_github_issue_url("iicefreeeze/JIMPEE", "Clips", "Freeze", &huge_body);
        assert!(was_trunc);
        assert!(long_url.len() <= 2100);
    }

    #[test]
    fn extract_guid_hides_device_prefix() {
        let id = "{0.0.1.00000000}.{12345678-1234-1234-1234-1234567890ab}";
        assert_eq!(
            extract_device_guid_only(id),
            "{12345678-1234-1234-1234-1234567890ab}"
        );
    }

    #[test]
    fn config_summary_reports_clips_codec_tracks_and_game_flags() {
        let mut cfg = JimpeeConfig::default();
        cfg.clips.video_codec = "hevc".into();
        cfg.clips.separate_audio_tracks = true;
        cfg.clips.auto_detect_game = true;
        cfg.clips.replay_mode = audio_core::ReplayMode::Always;

        let summary = format_config_summary(&cfg);
        assert!(summary.contains("video_codec=hevc"));
        assert!(summary.contains("separate_audio_tracks=true"));
        assert!(summary.contains("auto_detect_game=true"));
        assert!(summary.contains("replay_mode=Always, replay_storage=Memory"));
    }

    #[test]
    fn bug_report_endpoint_validation_and_response_parsing() {
        assert!(is_valid_bug_report_endpoint(
            "https://jimpee-bug-report.example.workers.dev/report",
            false
        ));
        assert!(!is_valid_bug_report_endpoint(
            "http://jimpee-bug-report.example.workers.dev/report",
            true
        ));
        assert!(!is_valid_bug_report_endpoint(
            "http://127.0.0.1:8787/report",
            false
        ));
        assert!(is_valid_bug_report_endpoint(
            "http://127.0.0.1:8787/report",
            true
        ));
        assert!(!is_valid_bug_report_endpoint(
            "https://user@evil.example/report",
            false
        ));
        assert!(!is_valid_bug_report_endpoint(
            "file:///C:/Windows/System32/calc.exe",
            true
        ));

        let ok = parse_bug_report_http_response(
            "201",
            r#"{"ok":true,"issue_number":19,"issue_url":"https://github.com/iicefreeeze/JIMPEE/issues/19"}"#,
        );
        assert_eq!(
            ok,
            BugReportSubmitResult::Submitted {
                issue_number: Some(19),
                issue_url: Some("https://github.com/iicefreeeze/JIMPEE/issues/19".into()),
            }
        );

        // Reject untrusted issue_url host even on HTTP 201
        let untrusted = parse_bug_report_http_response(
            "201",
            r#"{"ok":true,"issue_number":20,"issue_url":"https://evil.example/phish"}"#,
        );
        assert_eq!(
            untrusted,
            BugReportSubmitResult::Submitted {
                issue_number: Some(20),
                issue_url: None,
            }
        );

        let rl = parse_bug_report_http_response("429", r#"{"ok":false,"error":"Slow down"}"#);
        assert_eq!(rl, BugReportSubmitResult::RateLimited("Slow down".into()));

        let err = parse_bug_report_http_response("400", r#"{"ok":false,"error":"Too short"}"#);
        assert_eq!(err, BugReportSubmitResult::Error("Too short".into()));
    }

    #[test]
    fn direct_diagnostics_truncation_closes_markdown_blocks() {
        let huge = format!(
            "### System & Audio Diagnostics\n\n<details>\n<summary>Logs</summary>\n\n```\n{}\n```\n</details>\n",
            "line\n".repeat(400)
        );
        let trimmed = truncate_markdown_bytes(&huge, 500);
        assert!(trimmed.len() <= 550);
        assert_eq!(trimmed.matches("```").count() % 2, 0);
        assert_eq!(
            trimmed.matches("<details>").count(),
            trimmed.matches("</details>").count()
        );
    }

    #[cfg(windows)]
    #[test]
    fn submit_bug_report_posts_json_via_stdin_to_local_relay() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_bg = captured.clone();

        let srv = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(3)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut content_len: Option<usize> = None;
                let mut header_end: Option<usize> = None;

                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().ok();
                                    }
                                }
                            }
                        }
                    }
                    if let (Some(hend), Some(clen)) = (header_end, content_len) {
                        if raw.len() >= hend + clen {
                            break;
                        }
                    }
                }

                *captured_bg.lock().unwrap() = String::from_utf8_lossy(&raw).into_owned();
                let resp_body = r#"{"ok":true,"issue_number":77,"issue_url":"https://github.com/iicefreeeze/JIMPEE/issues/77"}"#;
                let resp = format!(
                    "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let payload = BugReportPayload {
            category: "Clips".into(),
            title: "Clip export stalls".into(),
            description: "Exporting a 30s clip stalls at 99%.".into(),
            steps: "1. Save clip\n2. Click Export".into(),
            contact: String::new(),
            app_version: CURRENT_VERSION.into(),
            diagnostics_markdown: Some("### System & Audio Diagnostics\n- **JIMPEE:** test".into()),
            website: "should-be-cleared".into(),
        };

        let endpoint = format!("http://127.0.0.1:{port}/report");
        let res = submit_bug_report(&endpoint, &payload);
        let _ = srv.join();

        assert_eq!(
            res,
            BugReportSubmitResult::Submitted {
                issue_number: Some(77),
                issue_url: Some("https://github.com/iicefreeeze/JIMPEE/issues/77".into()),
            }
        );

        let req_text = captured.lock().unwrap().clone();
        assert!(req_text.starts_with("POST /report HTTP/1.1"));
        assert!(req_text
            .to_ascii_lowercase()
            .contains("x-jimpee-client: jimpee-desktop"));
        assert!(req_text.contains(r#""category":"Clips""#));
        assert!(req_text.contains(r#""website":"""#));
    }
}
