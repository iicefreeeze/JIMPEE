use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Official GitHub repository for JIMPEE releases & automatic updates.
pub const GITHUB_REPO: &str = "iicefreeeze/JIMPEE";

/// Current JIMPEE version from Cargo workspace metadata.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub release_name: String,
    pub notes: String,
    pub asset_name: String,
    pub zip_url: String,
    pub sha256_url: Option<String>,
    pub html_url: String,
    pub is_newer: bool,
}

#[derive(Debug, Clone)]
pub enum UpdateCheckResult {
    UpToDate(String),
    Available(UpdateInfo),
    NoReleasesYet,
    Error(String),
}

fn parse_semver_parts(v: &str) -> (u64, u64, u64) {
    let clean = v
        .trim()
        .trim_start_matches(['v', 'V'])
        .split(['-', '+'])
        .next()
        .unwrap_or("0.0.0");
    let mut it = clean.split('.');
    let major = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let patch = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (major, minor, patch)
}

/// Returns true if `latest` is strictly newer than `current` (e.g. `v0.2.0` > `0.1.0`, `0.10.0` > `0.9.0`).
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    parse_semver_parts(latest) > parse_semver_parts(current)
}

/// Parses a GitHub `/releases/latest` JSON payload into `UpdateInfo`.
pub fn parse_github_release_json(json_str: &str, current_version: &str) -> Result<UpdateInfo, String> {
    let val: Value =
        serde_json::from_str(json_str).map_err(|e| format!("Invalid GitHub API JSON: {e}"))?;

    let tag = val
        .get("tag_name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "GitHub release missing tag_name".to_string())?
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();

    let release_name = val
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&tag)
        .to_string();

    let notes = val
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let html_url = val
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or("https://github.com/iicefreeeze/JIMPEE/releases")
        .to_string();

    let assets = val
        .get("assets")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    // Prefer JIMPEE-windows-x64.zip, otherwise accept any .zip asset
    let mut zip_asset: Option<(String, String)> = None;
    let mut sha_url: Option<String> = None;

    for a in &assets {
        let name = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let url = a
            .get("browser_download_url")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if name.is_empty() || url.is_empty() {
            continue;
        }
        let lower = name.to_lowercase();
        if lower.ends_with(".sha256") || lower.contains("checksum") {
            sha_url = Some(url.to_string());
        } else if lower.ends_with(".zip") {
            let is_preferred = lower.contains("jimpee") && lower.contains("win");
            if zip_asset.is_none() || is_preferred {
                zip_asset = Some((name.to_string(), url.to_string()));
            }
        }
    }

    let (asset_name, zip_url) = zip_asset.ok_or_else(|| {
        "Release found on GitHub, but no Windows .zip asset is attached yet.".to_string()
    })?;

    let is_newer = is_newer_version(current_version, &tag);
    Ok(UpdateInfo {
        current_version: current_version.trim_start_matches(['v', 'V']).to_string(),
        latest_version: tag,
        release_name,
        notes,
        asset_name,
        zip_url,
        sha256_url: sha_url,
        html_url,
        is_newer,
    })
}

/// Extracts the expected lowercase hex SHA-256 hash for `asset_name` from a `checksums.sha256` file.
pub fn parse_sha256_for_asset(checksums_text: &str, asset_name: &str) -> Option<String> {
    let target_lower = asset_name.to_lowercase();
    let mut fallback: Option<String> = None;

    for raw_line in checksums_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let hash = parts.next()?.trim().to_lowercase();
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        if let Some(fname) = parts.next() {
            let clean_f = fname.trim_start_matches('*').to_lowercase();
            if clean_f == target_lower || clean_f.ends_with(&target_lower) {
                return Some(hash);
            }
        } else if fallback.is_none() {
            fallback = Some(hash);
        }
    }
    fallback
}

/// Accepts a downloaded file only when the release publishes a matching SHA-256 for it.
pub fn verify_checksum(checksums: Option<&str>, asset: &str, actual: &str) -> Result<(), String> {
    let expected = checksums
        .and_then(|text| parse_sha256_for_asset(text, asset))
        .ok_or_else(|| {
            "Update not installed: its SHA-256 checksum could not be verified. Try again later."
                .to_string()
        })?;
    if !actual.eq_ignore_ascii_case(&expected) {
        return Err(format!(
            "Security check failed: SHA-256 mismatch (expected {expected}, got {actual}). Update aborted."
        ));
    }
    Ok(())
}

/// Queries GitHub Releases API for the latest JIMPEE release without blocking the UI.
pub fn check_for_updates(repo: &str, current_version: &str) -> UpdateCheckResult {
    let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let mut cmd = Command::new("curl.exe");
    cmd.args([
        "-sSL",
        "--connect-timeout",
        "8",
        "--max-time",
        "15",
        "-H",
        "Accept: application/vnd.github+json",
        "-H",
        &format!("User-Agent: JIMPEE-Updater/{current_version}"),
        "-w",
        "\nJIMPEE_HTTP:%{http_code}",
        &api_url,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = match cmd.output() {
        Ok(o) => o,
        Err(e) => return UpdateCheckResult::Error(format!("Could not run curl.exe: {e}")),
    };

    if !out.status.success() {
        return UpdateCheckResult::Error(
            "Unable to reach GitHub right now (check your internet connection).".into(),
        );
    }

    let text = String::from_utf8_lossy(&out.stdout);
    let (body, code) = match text.rsplit_once("\nJIMPEE_HTTP:") {
        Some((b, c)) => (b, c.trim()),
        None => (text.as_ref(), "200"),
    };

    match code {
        "404" => UpdateCheckResult::NoReleasesYet,
        "403" => UpdateCheckResult::Error(
            "GitHub API rate limit reached — try again in a few minutes.".into(),
        ),
        "200" => match parse_github_release_json(body, current_version) {
            Ok(info) => {
                if info.is_newer {
                    UpdateCheckResult::Available(info)
                } else {
                    UpdateCheckResult::UpToDate(info.latest_version)
                }
            }
            Err(e) => UpdateCheckResult::Error(e),
        },
        other => UpdateCheckResult::Error(format!("GitHub returned HTTP {other}.")),
    }
}

fn find_exe_dir_in_staging(root: &Path) -> Option<PathBuf> {
    if root.join("jimpee.exe").exists() {
        return Some(root.to_path_buf());
    }
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() && p.join("jimpee.exe").exists() {
                return Some(p);
            }
        }
    }
    None
}

fn compute_file_sha256(path: &Path) -> Result<String, String> {
    let mut cmd = Command::new("powershell.exe");
    let script = format!(
        "(Get-FileHash -Algorithm SHA256 -Path '{}').Hash.ToLower()",
        path.to_string_lossy().replace('\'', "''")
    );
    cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &script]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("Failed to compute SHA-256: {e}"))?;
    if !out.status.success() {
        return Err("SHA-256 verification failed to run.".into());
    }
    let hash = String::from_utf8_lossy(&out.stdout).trim().to_lowercase();
    if hash.len() != 64 {
        return Err("Unexpected SHA-256 output.".into());
    }
    Ok(hash)
}

fn download_text(url: &str, dest: &Path) -> Option<String> {
    let mut cmd = Command::new("curl.exe");
    cmd.args(["-sSL", "--fail", "--connect-timeout", "8", "--max-time", "20", "-o"])
        .arg(dest)
        .arg(url);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if !cmd.output().ok()?.status.success() {
        return None;
    }
    fs::read_to_string(dest).ok()
}

/// Downloads the release ZIP from GitHub, verifies its SHA-256 (mandatory), extracts it,
/// and spawns a detached swap script that updates the running binaries & relaunches JIMPEE.
/// On `Ok(())`, the caller should quit JIMPEE immediately so the swap completes smoothly.
pub fn download_and_apply_update<F>(info: &UpdateInfo, mut on_progress: F) -> Result<(), String>
where
    F: FnMut(f32, String),
{
    let work_dir = std::env::temp_dir().join("JIMPEE_update");
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir).map_err(|e| format!("Failed to create temp update dir: {e}"))?;

    let zip_path = work_dir.join(&info.asset_name);
    on_progress(0.15, format!("Downloading JIMPEE v{}...", info.latest_version));

    let mut dl = Command::new("curl.exe");
    dl.args([
        "-sSL",
        "--fail",
        "--connect-timeout",
        "10",
        "--max-time",
        "180",
        "-o",
        &zip_path.to_string_lossy(),
        &info.zip_url,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        dl.creation_flags(CREATE_NO_WINDOW);
    }
    let out = dl
        .output()
        .map_err(|e| format!("Failed to download update archive: {e}"))?;
    if !out.status.success() {
        return Err("Failed to download update package from GitHub.".into());
    }

    on_progress(0.55, "Verifying SHA-256 integrity checksum...".into());
    let checksums = info
        .sha256_url
        .as_deref()
        .and_then(|url| download_text(url, &work_dir.join("checksums.sha256")));
    let verified = compute_file_sha256(&zip_path)
        .and_then(|actual| verify_checksum(checksums.as_deref(), &info.asset_name, &actual));
    if let Err(e) = verified {
        let _ = fs::remove_dir_all(&work_dir);
        return Err(e);
    }

    // Extract into staging directory
    on_progress(0.75, "Extracting updated files...".into());
    let staging = work_dir.join("staging");
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;

    let mut tar = Command::new("tar.exe");
    tar.args([
        "-xf",
        &zip_path.to_string_lossy(),
        "-C",
        &staging.to_string_lossy(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        tar.creation_flags(CREATE_NO_WINDOW);
    }
    let tar_ok = tar.status().is_ok_and(|s| s.success());
    if !tar_ok {
        let mut ps = Command::new("powershell.exe");
        let cmd = format!(
            "Expand-Archive -Path '{}' -DestinationPath '{}' -Force",
            zip_path.to_string_lossy().replace('\'', "''"),
            staging.to_string_lossy().replace('\'', "''")
        );
        ps.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &cmd]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            ps.creation_flags(CREATE_NO_WINDOW);
        }
        let st = ps.status().map_err(|e| format!("Archive extraction failed: {e}"))?;
        if !st.success() {
            return Err("Failed to extract update ZIP.".into());
        }
    }

    let src_dir = find_exe_dir_in_staging(&staging).ok_or_else(|| {
        "Downloaded archive does not contain jimpee.exe.".to_string()
    })?;

    let current_exe =
        std::env::current_exe().map_err(|e| format!("Cannot locate current jimpee.exe: {e}"))?;
    let install_dir = current_exe
        .parent()
        .ok_or_else(|| "Cannot determine JIMPEE install directory.".to_string())?
        .to_path_buf();

    // Check if install_dir is writable without UAC elevation
    let probe_file = install_dir.join(".jimpee_write_test");
    let needs_uac = match fs::write(&probe_file, b"ok") {
        Ok(_) => {
            let _ = fs::remove_file(&probe_file);
            false
        }
        Err(_) => true,
    };

    on_progress(0.92, "Applying update & restarting JIMPEE...".into());
    let pid = std::process::id();
    let script_path = work_dir.join("apply_update.ps1");

    let script = format!(
        r#"$ErrorActionPreference = 'SilentlyContinue'
$oldPid = {pid}
for ($i = 0; $i -lt 60; $i++) {{
    if (-not (Get-Process -Id $oldPid -ErrorAction SilentlyContinue)) {{ break }}
    Start-Sleep -Milliseconds 150
}}
Start-Sleep -Milliseconds 300
$src = '{src}'
$dst = '{dst}'
Copy-Item -Path (Join-Path $src 'jimpee.exe') -Destination (Join-Path $dst 'jimpee.exe') -Force
if (Test-Path (Join-Path $src 'jimpee_apo.dll')) {{
    Copy-Item -Path (Join-Path $src 'jimpee_apo.dll') -Destination (Join-Path $dst 'jimpee_apo.dll') -Force
}}
if (Test-Path (Join-Path $src 'driver')) {{
    New-Item -ItemType Directory -Force -Path (Join-Path $dst 'driver') | Out-Null
    Copy-Item -Path (Join-Path $src 'driver\*') -Destination (Join-Path $dst 'driver') -Recurse -Force
}}
Start-Process explorer.exe -ArgumentList (Join-Path $dst 'jimpee.exe')
Start-Sleep -Seconds 2
Remove-Item -Path '{work}' -Recurse -Force -ErrorAction SilentlyContinue
"#,
        pid = pid,
        src = src_dir.to_string_lossy().replace('\'', "''"),
        dst = install_dir.to_string_lossy().replace('\'', "''"),
        work = work_dir.to_string_lossy().replace('\'', "''"),
    );

    fs::write(&script_path, script).map_err(|e| format!("Failed to write swap script: {e}"))?;

    if needs_uac {
        let elevate_cmd = format!(
            "Start-Process powershell.exe -Verb RunAs -WindowStyle Hidden -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-File','{}'",
            script_path.to_string_lossy().replace('\'', "''")
        );
        let mut p = Command::new("powershell.exe");
        p.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &elevate_cmd]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            p.creation_flags(CREATE_NO_WINDOW);
        }
        p.spawn()
            .map_err(|e| format!("Failed to launch elevated updater: {e}"))?;
    } else {
        let mut p = Command::new("powershell.exe");
        p.args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
            &script_path.to_string_lossy(),
        ]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            p.creation_flags(CREATE_NO_WINDOW);
        }
        p.spawn()
            .map_err(|e| format!("Failed to launch updater script: {e}"))?;
    }

    on_progress(1.0, "Restarting into updated JIMPEE...".into());
    Ok(())
}

/// Checks whether JIMPEE is configured to launch automatically on Windows sign-in (HKCU Run).
pub fn is_start_with_windows_enabled() -> bool {
    #[cfg(not(windows))]
    {
        false
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let out = Command::new("reg.exe")
            .args([
                "QUERY",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "JIMPEE",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        out.is_ok_and(|o| o.status.success())
    }
}

/// Enables or disables automatic launch with Windows (per-user registry key, zero admin needed).
pub fn set_start_with_windows(enabled: bool) -> Result<(), String> {
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if enabled {
            let exe = std::env::current_exe()
                .map_err(|e| format!("Could not resolve jimpee.exe path: {e}"))?;
            let val = format!("\"{}\"", exe.to_string_lossy());
            let out = Command::new("reg.exe")
                .args([
                    "ADD",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "JIMPEE",
                    "/t",
                    "REG_SZ",
                    "/d",
                    &val,
                    "/f",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err("Failed to enable Start with Windows.".into());
            }
        } else {
            let _ = Command::new("reg.exe")
                .args([
                    "DELETE",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "JIMPEE",
                    "/f",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }
        Ok(())
    }
}

/// Opens a URL in the user's default Windows browser using native `ShellExecuteW`
/// (unlike `explorer.exe`, it handles long query URLs cleanly and never opens File Explorer).
pub fn open_url_in_browser(url: &str) {
    #[cfg(windows)]
    {
        use windows::core::{w, PCWSTR};
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        let ret = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        // ShellExecuteW returns an HINSTANCE > 32 on success
        if (ret.0 as isize) <= 32 {
            log::warn!("ShellExecuteW failed to open URL (code {})", ret.0 as isize);
        }
    }
    #[cfg(not(windows))]
    let _ = url;
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZIP: &str = "JIMPEE-windows-x64.zip";

    #[test]
    fn update_is_installed_only_with_a_matching_checksum() {
        let good = "a".repeat(64);
        let other = "b".repeat(64);
        // Exact format written by scripts/build_release.ps1.
        let published = format!("{good}  {ZIP}\r\n{other}  JIMPEE-Setup-v0.2.0.exe\r\n");

        assert!(verify_checksum(Some(&published), ZIP, &good).is_ok());
        assert!(verify_checksum(Some(&published), ZIP, &good.to_uppercase()).is_ok());
        assert!(verify_checksum(Some(&published), ZIP, &other).is_err(), "altered file");
        assert!(verify_checksum(None, ZIP, &good).is_err(), "no checksum published or reachable");
        assert!(verify_checksum(Some("Not Found"), ZIP, &good).is_err(), "unreadable checksums");
        let unrelated = format!("{good}  JIMPEE-Setup-v0.2.0.exe\n");
        assert!(verify_checksum(Some(&unrelated), ZIP, &good).is_err(), "checksum of another file");
    }
}
