use crate::model::{EqPreset, JimpeeConfig};
use directories::ProjectDirs;
use std::fs;
use std::path::PathBuf;
use thiserror::Error;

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

pub fn load_config() -> JimpeeConfig {
    match config_file_path().and_then(|path| {
        if !path.exists() {
            return Ok(JimpeeConfig::default());
        }
        let raw = fs::read_to_string(path)?;
        let cfg: JimpeeConfig = serde_json::from_str(&raw)?;
        Ok(cfg)
    }) {
        Ok(cfg) => cfg,
        Err(err) => {
            log::warn!("Falling back to default JIMPEE config: {err}");
            JimpeeConfig::default()
        }
    }
}

/// Atomically persists the configuration to disk (write temp file + rename).
pub fn save_config(cfg: &JimpeeConfig) -> Result<(), ConfigError> {
    let path = config_file_path()?;
    let tmp_path = path.with_extension("json.tmp");
    let json = serde_json::to_string_pretty(cfg)?;
    fs::write(&tmp_path, json)?;
    fs::rename(&tmp_path, &path)?;
    Ok(())
}

pub fn save_preset_file(preset: &EqPreset) -> Result<PathBuf, ConfigError> {
    let safe_name: String = preset
        .id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();
    let path = presets_dir()?.join(format!("{safe_name}.json"));
    let json = serde_json::to_string_pretty(preset)?;
    fs::write(&path, json)?;
    Ok(path)
}
