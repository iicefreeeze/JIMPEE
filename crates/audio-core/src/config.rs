use crate::model::{EqPreset, JimpeeConfig};
use directories::ProjectDirs;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;

/// Serializes config reads/writes within the process so concurrent saves cannot race or corrupt.
static CONFIG_IO_LOCK: Mutex<()> = Mutex::new(());
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to resolve application config directory")]
    NoConfigDir,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

pub fn config_dir() -> Result<PathBuf, ConfigError> {
    if let Some(dirs) = ProjectDirs::from("com", "jimpee", "JIMPEE") {
        let dir = dirs.config_dir().to_path_buf();
        fs::create_dir_all(&dir)?;
        return Ok(dir);
    }
    Err(ConfigError::NoConfigDir)
}

pub fn config_file_path() -> Result<PathBuf, ConfigError> {
    Ok(config_dir()?.join("config.json"))
}

pub fn presets_dir() -> Result<PathBuf, ConfigError> {
    let dir = config_dir()?.join("presets");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn backup_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".bak");
    PathBuf::from(os)
}

fn corrupt_path_for(path: &Path) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".corrupt.{ts}.{seq}"));
    PathBuf::from(os)
}

fn unique_temp_path_for(target: &Path) -> PathBuf {
    let pid = std::process::id();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.json");
    let tmp_name = format!("{file_name}.{pid}.{seq}.tmp");
    target
        .parent()
        .map(|p| p.join(&tmp_name))
        .unwrap_or_else(|| PathBuf::from(tmp_name))
}

/// Crash-safe atomic write: unique sibling temp file -> write_all -> sync_all -> close -> rename with Windows retry.
fn atomic_write_bytes(target: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let tmp_path = unique_temp_path_for(target);
    {
        let mut file = File::create(&tmp_path)?;
        if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(ConfigError::Io(err));
        }
    }

    // Brief retry loop for transient Windows AV / Explorer sharing violations on rename.
    let mut last_err = None;
    for attempt in 0..5u32 {
        match fs::rename(&tmp_path, target) {
            Ok(()) => return Ok(()),
            Err(err) => {
                let retryable = matches!(
                    err.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::AlreadyExists
                ) || err.raw_os_error() == Some(5)
                    || err.raw_os_error() == Some(32);
                last_err = Some(err);
                if !retryable || attempt == 4 {
                    break;
                }
                thread::sleep(Duration::from_millis(5 * (attempt as u64 + 1)));
            }
        }
    }

    let _ = fs::remove_file(&tmp_path);
    Err(ConfigError::Io(last_err.unwrap_or_else(|| {
        std::io::Error::other("atomic rename failed")
    })))
}

fn try_parse_config_file(path: &Path) -> Result<JimpeeConfig, ConfigError> {
    let raw = fs::read_to_string(path)?;
    let mut cfg: JimpeeConfig = serde_json::from_str(&raw)?;
    cfg.sanitize();
    Ok(cfg)
}

/// Loads config from an explicit path with corrupt-file quarantine, `.bak` fallback, and sanitization.
pub fn load_config_from_path(path: &Path) -> JimpeeConfig {
    let _guard = CONFIG_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    if path.exists() {
        match try_parse_config_file(path) {
            Ok(cfg) => return cfg,
            Err(err) => {
                log::warn!("Corrupt or unreadable JIMPEE config at {:?}: {err}", path);
                let quarantine = corrupt_path_for(path);
                if let Err(q_err) = fs::copy(path, &quarantine) {
                    log::warn!(
                        "Failed to quarantine corrupt config to {:?}: {q_err}",
                        quarantine
                    );
                } else {
                    log::warn!("Quarantined unreadable config to {:?}", quarantine);
                }
            }
        }
    }

    let bak_path = backup_path_for(path);
    if bak_path.exists() {
        match try_parse_config_file(&bak_path) {
            Ok(cfg) => {
                log::warn!("Recovered JIMPEE config from backup {:?}", bak_path);
                return cfg;
            }
            Err(err) => {
                log::warn!(
                    "Backup JIMPEE config {:?} was also unreadable: {err}",
                    bak_path
                );
            }
        }
    }

    JimpeeConfig::default()
}

pub fn load_config() -> JimpeeConfig {
    match config_file_path() {
        Ok(path) => load_config_from_path(&path),
        Err(err) => {
            log::warn!("Falling back to default JIMPEE config: {err}");
            JimpeeConfig::default()
        }
    }
}

/// Atomically persists the configuration to an explicit path (mutex-serialized, unique temp file,
/// `sync_all`, `.bak` rotation of prior valid config, and Windows-safe rename retry).
pub fn save_config_to_path(path: &Path, cfg: &JimpeeConfig) -> Result<(), ConfigError> {
    let _guard = CONFIG_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let mut clean = cfg.clone();
    clean.sanitize();
    let json = serde_json::to_string_pretty(&clean)?;

    // Preserve previous valid config into `.bak` before replacing the primary file
    if path.exists() {
        if let Ok(existing_raw) = fs::read(path) {
            if serde_json::from_slice::<JimpeeConfig>(&existing_raw).is_ok() {
                let bak_path = backup_path_for(path);
                let _ = atomic_write_bytes(&bak_path, &existing_raw);
            }
        }
    }

    atomic_write_bytes(path, json.as_bytes())
}

/// Atomically persists the configuration to disk (write unique temp file + `sync_all` + `.bak` + rename).
pub fn save_config(cfg: &JimpeeConfig) -> Result<(), ConfigError> {
    let path = config_file_path()?;
    save_config_to_path(&path, cfg)
}

fn is_windows_reserved_device_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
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

/// Produces a Windows-safe, non-empty, length-capped filename stem for an EQ preset ID.
pub fn sanitize_preset_filename(id: &str) -> String {
    let mut safe: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();

    if safe.is_empty() || safe.chars().all(|c| c == '_' || c == '-') {
        safe = "preset".to_string();
    }
    if is_windows_reserved_device_name(&safe) {
        safe = format!("preset_{safe}");
    }
    safe
}

/// Atomically persists an EQ preset file into `dir` using a Windows-safe filename.
pub fn save_preset_to_dir(dir: &Path, preset: &EqPreset) -> Result<PathBuf, ConfigError> {
    let safe_name = sanitize_preset_filename(&preset.id);
    let path = dir.join(format!("{safe_name}.json"));
    let json = serde_json::to_string_pretty(preset)?;
    atomic_write_bytes(&path, json.as_bytes())?;
    Ok(path)
}

pub fn save_preset_file(preset: &EqPreset) -> Result<PathBuf, ConfigError> {
    let dir = presets_dir()?;
    save_preset_to_dir(&dir, preset)
}
