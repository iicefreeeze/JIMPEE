use crate::com::system32_binary;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Official GitHub repository for JIMPEE releases & automatic updates.
pub const GITHUB_REPO: &str = "iicefreeeze/JIMPEE";

/// Current JIMPEE version from Cargo workspace metadata.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const ALLOWED_GITHUB_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "codeload.github.com",
    "uploads.github.com",
];

const MAX_ZIP_ENTRIES: usize = 1000;
const MAX_ZIP_UNCOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;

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

// ============================================================================
// Pure-Rust FIPS 180-4 SHA-256 (zero external deps, zero PowerShell shelling)
// ============================================================================

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256State {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256State {
    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
        self.h[5] = self.h[5].wrapping_add(f);
        self.h[6] = self.h[6].wrapping_add(g);
        self.h[7] = self.h[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf.fill(0);
            self.buf_len = 0;
        } else {
            self.buf[self.buf_len..56].fill(0);
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut hex = String::with_capacity(64);
        for word in self.h {
            hex.push_str(&format!("{word:08x}"));
        }
        hex
    }
}

#[cfg(test)]
pub(crate) fn sha256_bytes(data: &[u8]) -> String {
    let mut state = Sha256State::new();
    state.update(data);
    state.finalize_hex()
}

fn compute_file_sha256(path: &Path) -> Result<String, String> {
    let file = File::open(path).map_err(|e| format!("Failed to open file for SHA-256: {e}"))?;
    let mut reader = BufReader::new(file);
    let mut state = Sha256State::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("Failed reading file for SHA-256: {e}"))?;
        if n == 0 {
            break;
        }
        state.update(&buf[..n]);
    }
    Ok(state.finalize_hex())
}

// ============================================================================
// Validation helpers (URL allowlist, asset basename, browser URL, ZIP safety)
// ============================================================================

/// Validates that a GitHub repo slug is strictly `<owner>/<repo>` with safe characters.
pub(crate) fn is_valid_github_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return false;
    }
    let valid_part = |s: &str| {
        !s.starts_with('.')
            && !s.contains("..")
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    valid_part(owner) && valid_part(name)
}

/// Validates that an updater download URL uses `https://` and targets an official GitHub host.
pub(crate) fn is_allowed_github_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if rest.is_empty()
        || url
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7F || matches!(b, b'\'' | b'"' | b'`' | b'\\'))
    {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        return false;
    }
    let host_lower = authority.to_ascii_lowercase();
    ALLOWED_GITHUB_HOSTS.iter().any(|&h| h == host_lower)
}

/// Strictly validates a release asset filename to a safe basename (`[A-Za-z0-9._-]`),
/// rejecting path traversal (`..`), slashes, drive letters, and leading dots.
pub(crate) fn is_safe_asset_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 128 || name.starts_with('.') || name.contains("..") {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Validates that a URL is strictly `https://` or `http://` with no whitespace, control
/// characters, or shell/quote metacharacters before passing to `ShellExecuteW`.
pub(crate) fn is_safe_browser_url(url: &str) -> bool {
    let rest = if let Some(r) = url.strip_prefix("https://") {
        r
    } else if let Some(r) = url.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    if url
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7F || matches!(b, b'"' | b'<' | b'>' | b'`' | b'\\'))
    {
        return false;
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty() && !host.starts_with('.')
}

/// Inspects a ZIP archive's Central Directory in pure Rust BEFORE extraction to reject
/// zip-slip (`..`), absolute paths, drive letters, symlinks, reparse points, and zip bombs.
pub(crate) fn validate_zip_archive(zip_path: &Path) -> Result<(), String> {
    let mut file =
        File::open(zip_path).map_err(|e| format!("Failed to open update archive: {e}"))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("Failed to stat update archive: {e}"))?
        .len();
    if file_len < 22 {
        return Err("Update archive is too small to be a valid ZIP.".into());
    }

    // Locate End of Central Directory (PK\x05\x06) within the trailing 65,557 bytes.
    let tail_len = file_len.min(65_557) as usize;
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))
        .map_err(|e| format!("Failed seeking ZIP EOCD: {e}"))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)
        .map_err(|e| format!("Failed reading ZIP EOCD: {e}"))?;

    let mut eocd_pos = None;
    for i in (0..=tail_len - 22).rev() {
        if tail[i..i + 4] == [0x50, 0x4B, 0x05, 0x06] {
            let comment_len = u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize;
            if i + 22 + comment_len == tail_len {
                eocd_pos = Some(i);
                break;
            }
        }
    }
    let eocd_idx = eocd_pos.ok_or_else(|| "Invalid ZIP archive (missing EOCD).".to_string())?;
    let eocd = &tail[eocd_idx..eocd_idx + 22];

    let total_entries = u16::from_le_bytes([eocd[10], eocd[11]]) as usize;
    let cd_size = u32::from_le_bytes([eocd[12], eocd[13], eocd[14], eocd[15]]) as u64;
    let cd_offset = u32::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19]]) as u64;

    if total_entries == 0 || total_entries == 0xFFFF || total_entries > MAX_ZIP_ENTRIES {
        return Err(format!(
            "Unsafe ZIP entry count ({total_entries}); update aborted."
        ));
    }
    if cd_size > 4 * 1024 * 1024 || cd_offset.saturating_add(cd_size) > file_len {
        return Err("Corrupt or oversized ZIP central directory.".into());
    }

    file.seek(SeekFrom::Start(cd_offset))
        .map_err(|e| format!("Failed seeking ZIP central directory: {e}"))?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd)
        .map_err(|e| format!("Failed reading ZIP central directory: {e}"))?;

    let mut pos = 0usize;
    let mut total_uncompressed: u64 = 0;

    for _ in 0..total_entries {
        if pos + 46 > cd.len() || cd[pos..pos + 4] != [0x50, 0x4B, 0x01, 0x02] {
            return Err("Corrupt ZIP central directory header.".into());
        }
        let version_made_by = u16::from_le_bytes([cd[pos + 4], cd[pos + 5]]);
        let uncomp_size =
            u32::from_le_bytes([cd[pos + 24], cd[pos + 25], cd[pos + 26], cd[pos + 27]]) as u64;
        let name_len = u16::from_le_bytes([cd[pos + 28], cd[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd[pos + 30], cd[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([cd[pos + 32], cd[pos + 33]]) as usize;
        let ext_attr = u32::from_le_bytes([cd[pos + 38], cd[pos + 39], cd[pos + 40], cd[pos + 41]]);

        let name_start = pos + 46;
        let name_end = name_start + name_len;
        if name_end + extra_len + comment_len > cd.len() {
            return Err("Truncated ZIP central directory entry.".into());
        }

        let name = std::str::from_utf8(&cd[name_start..name_end])
            .map_err(|_| "ZIP archive contains non-UTF-8 entry path.".to_string())?;
        if name.is_empty()
            || name.contains('\0')
            || name.starts_with('/')
            || name.starts_with('\\')
            || name.contains(':')
        {
            return Err(format!(
                "Security check failed: unsafe ZIP entry path '{name}'."
            ));
        }
        for part in name.split(['/', '\\']) {
            if part == ".." {
                return Err(format!(
                    "Security check failed: zip-slip traversal in entry '{name}'."
                ));
            }
        }

        // Reject Unix symlinks (mode 0o120000) and Windows reparse points (0x0400)
        let host_os = version_made_by >> 8;
        let unix_mode = (ext_attr >> 16) & 0o170000;
        if host_os == 3 && unix_mode == 0o120000 {
            return Err(format!(
                "Security check failed: ZIP contains symlink entry '{name}'."
            ));
        }
        if matches!(host_os, 0 | 10 | 14) && (ext_attr & 0x0400) != 0 {
            return Err(format!(
                "Security check failed: ZIP contains reparse point entry '{name}'."
            ));
        }

        total_uncompressed = total_uncompressed.saturating_add(uncomp_size);
        if total_uncompressed > MAX_ZIP_UNCOMPRESSED_BYTES {
            return Err("Security check failed: update archive exceeds size limit.".into());
        }

        pos = name_end + extra_len + comment_len;
    }

    Ok(())
}

/// Recursively verifies an extracted directory contains no symlinks/reparse points and that
/// every resolved file stays strictly inside `canonical_root`.
fn verify_extracted_tree_safe(root: &Path) -> Result<(), String> {
    let canonical_root =
        fs::canonicalize(root).map_err(|e| format!("Failed to canonicalize staging dir: {e}"))?;
    let mut stack = vec![canonical_root.clone()];

    while let Some(dir) = stack.pop() {
        let entries =
            fs::read_dir(&dir).map_err(|e| format!("Failed scanning extracted files: {e}"))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("Failed reading extracted entry: {e}"))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("Failed inspecting extracted entry: {e}"))?;
            if meta.file_type().is_symlink() {
                return Err("Security check failed: extracted archive contains a symlink.".into());
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
                if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    return Err(
                        "Security check failed: extracted archive contains a reparse point.".into(),
                    );
                }
            }
            let canon = fs::canonicalize(&path)
                .map_err(|e| format!("Failed canonicalizing extracted path: {e}"))?;
            if !canon.starts_with(&canonical_root) {
                return Err(
                    "Security check failed: extracted file escaped staging directory.".into(),
                );
            }
            if meta.is_dir() {
                stack.push(canon);
            }
        }
    }
    Ok(())
}

fn create_unique_work_dir() -> Result<PathBuf, String> {
    static NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);
    let base = std::env::temp_dir();
    let pid = std::process::id();

    for _ in 0..8 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let ctr = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let addr = (&ctr as *const u64) as u64;
        // SplitMix64 mixing for unpredictable non-colliding hex directory name
        let mut z = nanos ^ ctr.wrapping_mul(0x9e3779b97f4a7c15) ^ addr;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^= z >> 31;

        let dir = base.join(format!("JIMPEE_upd_{pid}_{z:016x}"));
        if fs::create_dir(&dir).is_ok() {
            return Ok(dir);
        }
    }
    Err("Failed to create a unique temporary update directory.".into())
}

// ============================================================================
// Version & GitHub Release parsing
// ============================================================================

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
pub fn parse_github_release_json(
    json_str: &str,
    current_version: &str,
) -> Result<UpdateInfo, String> {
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

    let raw_html_url = val
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or("https://github.com/iicefreeeze/JIMPEE/releases");
    let html_url = if is_allowed_github_url(raw_html_url) {
        raw_html_url.to_string()
    } else {
        "https://github.com/iicefreeeze/JIMPEE/releases".to_string()
    };

    let assets = val
        .get("assets")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    // Prefer JIMPEE-windows-x64.zip, otherwise accept any safe .zip asset from an allowed GitHub host
    let mut zip_asset: Option<(String, String)> = None;
    let mut sha_url: Option<String> = None;

    for a in &assets {
        let name = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let url = a
            .get("browser_download_url")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !is_safe_asset_name(name) || !is_allowed_github_url(url) {
            continue;
        }
        let lower = name.to_ascii_lowercase();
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
        "Release found on GitHub, but no valid Windows .zip asset is attached yet.".to_string()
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
/// Requires an exact case-insensitive filename match (optional leading `*` or `./` only);
/// never accepts loose suffix matches or unlabelled hash-only lines.
pub fn parse_sha256_for_asset(checksums_text: &str, asset_name: &str) -> Option<String> {
    if !is_safe_asset_name(asset_name) {
        return None;
    }
    let target_lower = asset_name.to_ascii_lowercase();

    for raw_line in checksums_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let hash = parts.next()?.trim().to_ascii_lowercase();
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let fname = match parts.next() {
            Some(f) => f,
            None => continue,
        };
        // Reject trailing junk tokens on the same line
        if parts.next().is_some() {
            continue;
        }
        let clean_f = fname
            .trim_start_matches('*')
            .trim_start_matches("./")
            .trim_start_matches(".\\")
            .to_ascii_lowercase();
        if clean_f == target_lower {
            return Some(hash);
        }
    }
    None
}

/// Queries GitHub Releases API for the latest JIMPEE release without blocking the UI.
pub fn check_for_updates(repo: &str, current_version: &str) -> UpdateCheckResult {
    if !is_valid_github_repo(repo) {
        return UpdateCheckResult::Error("Invalid GitHub repository identifier.".into());
    }
    let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let mut cmd = Command::new(system32_binary("curl.exe"));
    cmd.args([
        "--proto",
        "=https",
        "--tlsv1.2",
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
    if root.join("jimpee.exe").is_file() {
        return Some(root.to_path_buf());
    }
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() && p.join("jimpee.exe").is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// Static swap script (ZERO string interpolation of paths!) — reads all paths from a JSON manifest
/// via `-ManifestPath`, fails loudly on errors, handles locked `jimpee_apo.dll`, and quotes paths
/// safely even when usernames or `C:\Program Files\JIMPEE` contain spaces or Unicode characters.
const APPLY_UPDATE_PS1: &str = r#"param(
    [Parameter(Mandatory = $true)]
    [string]$ManifestPath
)

$ErrorActionPreference = 'Stop'

$m = Get-Content -LiteralPath $ManifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
$oldPid = [int]$m.old_pid
$src = [string]$m.src_dir
$dst = [string]$m.dst_dir
$work = [string]$m.work_dir

for ($i = 0; $i -lt 100; $i++) {
    if (-not (Get-Process -Id $oldPid -ErrorAction SilentlyContinue)) { break }
    Start-Sleep -Milliseconds 150
}
Start-Sleep -Milliseconds 300

function Copy-WithRetry([string]$from, [string]$to) {
    $lastErr = $null
    for ($attempt = 0; $attempt -lt 10; $attempt++) {
        try {
            Copy-Item -LiteralPath $from -Destination $to -Force
            return
        } catch {
            $lastErr = $_
            Start-Sleep -Milliseconds 250
        }
    }
    throw $lastErr
}

$srcExe = Join-Path $src 'jimpee.exe'
$dstExe = Join-Path $dst 'jimpee.exe'
Copy-WithRetry $srcExe $dstExe

$srcApo = Join-Path $src 'jimpee_apo.dll'
if (Test-Path -LiteralPath $srcApo) {
    $dstApo = Join-Path $dst 'jimpee_apo.dll'
    try {
        Copy-Item -LiteralPath $srcApo -Destination $dstApo -Force
    } catch {
        # Loaded DLL in audiodg.exe can be renamed aside on Windows before copying the replacement
        $oldApo = "$dstApo.old"
        Remove-Item -LiteralPath $oldApo -Force -ErrorAction SilentlyContinue
        if (Test-Path -LiteralPath $dstApo) {
            try {
                Move-Item -LiteralPath $dstApo -Destination $oldApo -Force
                Copy-Item -LiteralPath $srcApo -Destination $dstApo -Force
            } catch {
                $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
                if ($isAdmin) {
                    Restart-Service -Name 'Audiosrv' -Force -ErrorAction SilentlyContinue
                    Start-Sleep -Milliseconds 600
                    Copy-WithRetry $srcApo $dstApo
                } else {
                    throw
                }
            }
        } else {
            throw
        }
    }
}

$srcDriver = Join-Path $src 'driver'
if (Test-Path -LiteralPath $srcDriver) {
    $dstDriver = Join-Path $dst 'driver'
    New-Item -ItemType Directory -Force -Path $dstDriver | Out-Null
    Get-ChildItem -LiteralPath $srcDriver -Force | ForEach-Object {
        Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $dstDriver $_.Name) -Recurse -Force
    }
}

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if ($isAdmin) {
    try {
        $shell = New-Object -ComObject Shell.Application
        $shell.ShellExecute($dstExe, '', $dst, 'open', 1)
    } catch {
        Start-Process -FilePath $dstExe -WorkingDirectory $dst
    }
} else {
    Start-Process -FilePath $dstExe -WorkingDirectory $dst
}

Start-Sleep -Seconds 2
Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
"#;

#[cfg(windows)]
fn launch_swap_script(
    script_path: &Path,
    manifest_path: &Path,
    needs_uac: bool,
) -> Result<(), String> {
    let ps_exe = system32_binary(r"WindowsPowerShell\v1.0\powershell.exe");

    if needs_uac {
        use crate::com::SystemModuleGuard;
        use windows::core::{s, w, PCWSTR};
        use windows::Win32::Foundation::{
            CloseHandle, GetLastError, BOOL, ERROR_CANCELLED, HANDLE,
        };
        use windows::Win32::System::LibraryLoader::GetProcAddress;
        use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS};
        use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

        #[repr(C)]
        struct ShellExecuteInfoW {
            cb_size: u32,
            f_mask: u32,
            hwnd: *mut std::ffi::c_void,
            lp_verb: PCWSTR,
            lp_file: PCWSTR,
            lp_parameters: PCWSTR,
            lp_directory: PCWSTR,
            n_show: i32,
            h_inst_app: *mut std::ffi::c_void,
            lp_id_list: *mut std::ffi::c_void,
            lp_class: PCWSTR,
            hkey_class: *mut std::ffi::c_void,
            dw_hot_key: u32,
            h_monitor_or_icon: *mut std::ffi::c_void,
            h_process: HANDLE,
        }

        let shell32 = SystemModuleGuard::load(w!("shell32.dll"))
            .ok_or_else(|| "Failed to load System32\\shell32.dll".to_string())?;

        let ps_wide: Vec<u16> = ps_exe
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // Both paths live inside our ASCII-safe random temp dir; properly double-quoted for spaces.
        let params = format!(
            "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File \"{}\" -ManifestPath \"{}\"",
            script_path.to_string_lossy(),
            manifest_path.to_string_lossy()
        );
        let params_wide: Vec<u16> = params.encode_utf16().chain(std::iter::once(0)).collect();

        unsafe {
            let proc_addr = GetProcAddress(shell32.raw(), s!("ShellExecuteExW"))
                .ok_or_else(|| "ShellExecuteExW not found in shell32.dll".to_string())?;
            type ShellExecuteExWFn = unsafe extern "system" fn(*mut ShellExecuteInfoW) -> BOOL;
            let shell_exec_ex: ShellExecuteExWFn = std::mem::transmute(proc_addr);

            let mut sei = ShellExecuteInfoW {
                cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
                f_mask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
                hwnd: std::ptr::null_mut(),
                lp_verb: w!("runas"),
                lp_file: PCWSTR(ps_wide.as_ptr()),
                lp_parameters: PCWSTR(params_wide.as_ptr()),
                lp_directory: PCWSTR::null(),
                n_show: SW_HIDE.0,
                h_inst_app: std::ptr::null_mut(),
                lp_id_list: std::ptr::null_mut(),
                lp_class: PCWSTR::null(),
                hkey_class: std::ptr::null_mut(),
                dw_hot_key: 0,
                h_monitor_or_icon: std::ptr::null_mut(),
                h_process: HANDLE::default(),
            };

            if shell_exec_ex(&mut sei).as_bool() {
                if !sei.h_process.is_invalid() && !sei.h_process.0.is_null() {
                    let _ = CloseHandle(sei.h_process);
                }
                Ok(())
            } else {
                let err = GetLastError();
                if err == ERROR_CANCELLED {
                    Err("Update cancelled: administrator permission was declined.".into())
                } else {
                    Err(format!(
                        "Failed to launch elevated updater (Win32 error {}).",
                        err.0
                    ))
                }
            }
        }
    } else {
        use std::os::windows::process::CommandExt;
        let mut p = Command::new(&ps_exe);
        p.args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
            &script_path.to_string_lossy(),
            "-ManifestPath",
            &manifest_path.to_string_lossy(),
        ])
        .creation_flags(CREATE_NO_WINDOW);
        p.spawn()
            .map(|_| ())
            .map_err(|e| format!("Failed to launch updater script: {e}"))
    }
}

#[cfg(not(windows))]
fn launch_swap_script(
    _script_path: &Path,
    _manifest_path: &Path,
    _needs_uac: bool,
) -> Result<(), String> {
    Err("Self-update swap is only supported on Windows.".into())
}

/// Downloads the release ZIP from GitHub, verifies SHA-256 (fail-closed!), validates archive
/// entries against zip-slip/symlinks, extracts it, and spawns a detached swap script that updates
/// the running binaries & relaunches JIMPEE.
/// On `Ok(())`, the caller should quit JIMPEE immediately so the swap completes smoothly.
pub fn download_and_apply_update<F>(info: &UpdateInfo, mut on_progress: F) -> Result<(), String>
where
    F: FnMut(f32, String),
{
    // Strict pre-flight security checks (fail closed BEFORE touching disk or network)
    if !is_safe_asset_name(&info.asset_name) {
        return Err("Security check failed: invalid update asset filename.".into());
    }
    if !is_allowed_github_url(&info.zip_url) {
        return Err("Security check failed: untrusted update download URL.".into());
    }
    let sha_url = info.sha256_url.as_deref().ok_or_else(|| {
        "Security check failed: release does not include a SHA-256 checksum file. Update aborted."
            .to_string()
    })?;
    if !is_allowed_github_url(sha_url) {
        return Err("Security check failed: untrusted SHA-256 checksum URL.".into());
    }

    let work_dir = create_unique_work_dir()?;
    let cleanup = |dir: &Path| {
        let _ = fs::remove_dir_all(dir);
    };

    let zip_path = work_dir.join(&info.asset_name);
    let curl_bin = system32_binary("curl.exe");
    on_progress(
        0.15,
        format!("Downloading JIMPEE v{}...", info.latest_version),
    );

    let mut dl = Command::new(&curl_bin);
    dl.args([
        "--proto",
        "=https",
        "--tlsv1.2",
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
    let out = dl.output().map_err(|e| {
        cleanup(&work_dir);
        format!("Failed to download update archive: {e}")
    })?;
    if !out.status.success() {
        cleanup(&work_dir);
        return Err("Failed to download update package from GitHub.".into());
    }

    // Fail-closed SHA-256 integrity verification (pure Rust, zero PowerShell)
    on_progress(0.55, "Verifying SHA-256 integrity checksum...".into());
    let sha_path = work_dir.join("checksums.sha256");
    let mut dl_sha = Command::new(&curl_bin);
    dl_sha.args([
        "--proto",
        "=https",
        "--tlsv1.2",
        "-sSL",
        "--fail",
        "--connect-timeout",
        "8",
        "--max-time",
        "20",
        "-o",
        &sha_path.to_string_lossy(),
        sha_url,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        dl_sha.creation_flags(CREATE_NO_WINDOW);
    }
    let sha_out = dl_sha.output().map_err(|e| {
        cleanup(&work_dir);
        format!("Security check failed: could not download SHA-256 checksums: {e}")
    })?;
    if !sha_out.status.success() {
        cleanup(&work_dir);
        return Err(
            "Security check failed: failed to download SHA-256 checksum file. Update aborted."
                .into(),
        );
    }
    let text = fs::read_to_string(&sha_path).map_err(|e| {
        cleanup(&work_dir);
        format!("Security check failed: could not read SHA-256 checksum file: {e}")
    })?;
    let expected = parse_sha256_for_asset(&text, &info.asset_name).ok_or_else(|| {
        cleanup(&work_dir);
        format!(
            "Security check failed: no matching SHA-256 entry for '{}'. Update aborted.",
            info.asset_name
        )
    })?;
    let actual = compute_file_sha256(&zip_path).inspect_err(|_| {
        cleanup(&work_dir);
    })?;
    if actual != expected {
        cleanup(&work_dir);
        return Err(format!(
            "Security check failed: SHA-256 mismatch (expected {expected}, got {actual}). Update aborted."
        ));
    }

    // Inspect ZIP central directory BEFORE extracting (blocks zip-slip, symlinks, zip bombs)
    on_progress(0.70, "Validating & extracting updated files...".into());
    if let Err(e) = validate_zip_archive(&zip_path) {
        cleanup(&work_dir);
        return Err(e);
    }

    let staging = work_dir.join("staging");
    fs::create_dir(&staging).map_err(|e| {
        cleanup(&work_dir);
        e.to_string()
    })?;

    let mut tar = Command::new(system32_binary("tar.exe"));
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
        cleanup(&work_dir);
        return Err("Failed to extract update ZIP with System32\\tar.exe.".into());
    }

    if let Err(e) = verify_extracted_tree_safe(&staging) {
        cleanup(&work_dir);
        return Err(e);
    }

    let src_dir = match find_exe_dir_in_staging(&staging) {
        Some(d) => d,
        None => {
            cleanup(&work_dir);
            return Err("Downloaded archive does not contain jimpee.exe.".into());
        }
    };

    let current_exe = std::env::current_exe().map_err(|e| {
        cleanup(&work_dir);
        format!("Cannot locate current jimpee.exe: {e}")
    })?;
    let install_dir = match current_exe.parent() {
        Some(p) => p.to_path_buf(),
        None => {
            cleanup(&work_dir);
            return Err("Cannot determine JIMPEE install directory.".into());
        }
    };

    // Check if install_dir is writable without UAC elevation
    let probe_file = install_dir.join(format!(".jimpee_write_test_{}", std::process::id()));
    let needs_uac = match fs::write(&probe_file, b"ok") {
        Ok(_) => {
            let _ = fs::remove_file(&probe_file);
            false
        }
        Err(_) => true,
    };

    on_progress(0.92, "Applying update & restarting JIMPEE...".into());
    let script_path = work_dir.join("apply_update.ps1");
    let manifest_path = work_dir.join("update_manifest.json");

    let manifest = json!({
        "old_pid": std::process::id(),
        "src_dir": src_dir.to_string_lossy(),
        "dst_dir": install_dir.to_string_lossy(),
        "work_dir": work_dir.to_string_lossy(),
    });
    fs::write(&manifest_path, manifest.to_string()).map_err(|e| {
        cleanup(&work_dir);
        format!("Failed to write update manifest: {e}")
    })?;
    fs::write(&script_path, APPLY_UPDATE_PS1).map_err(|e| {
        cleanup(&work_dir);
        format!("Failed to write swap script: {e}")
    })?;

    if let Err(e) = launch_swap_script(&script_path, &manifest_path, needs_uac) {
        cleanup(&work_dir);
        return Err(e);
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
        let out = Command::new(system32_binary("reg.exe"))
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
        let reg_bin = system32_binary("reg.exe");
        if enabled {
            let exe = std::env::current_exe()
                .map_err(|e| format!("Could not resolve jimpee.exe path: {e}"))?;
            let val = format!("\"{}\"", exe.to_string_lossy());
            let out = Command::new(&reg_bin)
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
            let _ = Command::new(&reg_bin)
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

/// Opens a validated `https://` or `http://` URL in the user's default Windows browser using
/// native `ShellExecuteW` (never allows `file://`, UNC paths, or local executables).
pub fn open_url_in_browser(url: &str) {
    if !is_safe_browser_url(url) {
        log::warn!("Blocked unsafe URL in open_url_in_browser: '{url}'");
        return;
    }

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
