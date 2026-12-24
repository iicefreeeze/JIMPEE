use crate::model::{EqPreset, JimpeeConfig};
use directories::ProjectDirs;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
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

/// Result of reading the settings file.
#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: JimpeeConfig,
    /// True when no settings file existed yet.
    pub first_run: bool,
    /// Where the previous settings file was moved when it could not be read.
    pub set_aside: Option<PathBuf>,
}

pub fn load_config() -> JimpeeConfig {
    load_config_report().config
}

/// Loads the settings and reports whether this is the first run or the file was unreadable.
pub fn load_config_report() -> LoadedConfig {
    match config_file_path() {
        Ok(path) => load_config_from(&path),
        Err(err) => {
            log::warn!("Falling back to default JIMPEE config: {err}");
            LoadedConfig {
                config: JimpeeConfig::default(),
                first_run: false,
                set_aside: None,
            }
        }
    }
}

/// Loads settings from `path`. Missing values take their default; a file that cannot be read at all
/// is moved next to the original so the next save never overwrites it.
pub fn load_config_from(path: &Path) -> LoadedConfig {
    if !path.exists() {
        return LoadedConfig {
            config: JimpeeConfig::default(),
            first_run: true,
            set_aside: None,
        };
    }
    let parsed = fs::read_to_string(path)
        .map_err(ConfigError::from)
        .and_then(|raw| Ok(serde_json::from_str::<JimpeeConfig>(&raw)?));
    match parsed {
        Ok(mut config) => {
            config.restore_missing_channels();
            LoadedConfig {
                config,
                first_run: false,
                set_aside: None,
            }
        }
        Err(err) => {
            let set_aside = set_config_aside(path);
            log::warn!("Unreadable JIMPEE config ({err}); kept as {set_aside:?}, using defaults");
            LoadedConfig {
                config: JimpeeConfig::default(),
                first_run: false,
                set_aside,
            }
        }
    }
}

fn set_config_aside(path: &Path) -> Option<PathBuf> {
    let target = (1..1000)
        .map(|n| path.with_file_name(format!("config.unreadable-{n}.json")))
        .find(|p| !p.exists())?;
    fs::rename(path, &target).ok()?;
    Some(target)
}

/// Atomically persists the configuration to disk (write temp file + rename).
pub fn save_config(cfg: &JimpeeConfig) -> Result<(), ConfigError> {
    save_config_to(&config_file_path()?, cfg)
}

pub fn save_config_to(path: &Path, cfg: &JimpeeConfig) -> Result<(), ConfigError> {
    // Hotkeys, tray and UI save from different threads through the same temp file.
    static SAVE_LOCK: Mutex<()> = Mutex::new(());
    let _guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let tmp_path = path.with_extension("json.tmp");
    let json = serde_json::to_string_pretty(cfg)?;
    let mut file = fs::File::create(&tmp_path)?;
    file.write_all(json.as_bytes())?;
    // Reach the disk before replacing the old file, or a power cut could leave it empty.
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_path, path)?;
    Ok(())
}

/// Decides whether JIMPEE should start with Windows: the user's choice, else on for a new
/// installation, else whatever this PC already does.
pub fn resolve_autostart(choice: Option<bool>, first_run: bool, currently_on: bool) -> bool {
    choice.unwrap_or(first_run || currently_on)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ChannelId, SoundClip};
    use serde_json::Value;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("jimpee_cfg_{name}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn file(&self) -> PathBuf {
            self.0.join("config.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn customised() -> JimpeeConfig {
        let mut cfg = JimpeeConfig {
            chatmix: 0.5,
            custom_presets: vec![crate::built_in_presets()[0].clone()],
            ..Default::default()
        };
        cfg.app_routes.insert("discord.exe".into(), ChannelId::Chat);
        cfg.soundboard.clips.push(SoundClip {
            id: "clip_1".into(),
            name: "Horn".into(),
            path: "C:/horn.mp3".into(),
            volume: 0.4,
            hotkey: "Ctrl+1".into(),
            color_index: 2,
        });
        cfg
    }

    /// Lists the JSON pointer of every object key found in `v`.
    fn key_paths(v: &Value, at: &str, out: &mut Vec<(String, String)>) {
        match v {
            Value::Object(map) => {
                for (k, child) in map {
                    out.push((at.to_string(), k.clone()));
                    key_paths(child, &format!("{at}/{k}"), out);
                }
            }
            Value::Array(items) => {
                for (i, child) in items.iter().enumerate() {
                    key_paths(child, &format!("{at}/{i}"), out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn every_missing_field_falls_back_without_losing_the_rest() {
        let tmp = TempDir::new("missing");
        let full = serde_json::to_value(customised()).unwrap();
        let mut paths = Vec::new();
        key_paths(&full, "", &mut paths);
        assert!(paths.len() > 200, "expected to visit every setting, got {}", paths.len());

        for (parent, key) in paths {
            let mut v = full.clone();
            v.pointer_mut(&parent).unwrap().as_object_mut().unwrap().remove(&key);
            fs::write(tmp.file(), v.to_string()).unwrap();

            let loaded = load_config_from(&tmp.file());
            assert!(loaded.set_aside.is_none(), "removing {parent}/{key} rejected the whole file");
            if key != "chatmix" {
                assert_eq!(loaded.config.chatmix, 0.5, "removing {parent}/{key} reset other settings");
            }
            if !parent.starts_with("/app_routes") && key != "app_routes" && key != "discord.exe" {
                assert_eq!(loaded.config.app_routes.len(), 1, "removing {parent}/{key} lost app routes");
            }
        }
    }

    #[test]
    fn missing_channel_is_restored() {
        let tmp = TempDir::new("channel");
        let mut v = serde_json::to_value(customised()).unwrap();
        v["channels"].as_object_mut().unwrap().remove("aux");
        v["channel_dsp"].as_object_mut().unwrap().remove("game");
        v["channels"].as_object_mut().unwrap().remove("master");
        fs::write(tmp.file(), v.to_string()).unwrap();

        let cfg = load_config_from(&tmp.file()).config;
        assert_eq!(cfg.channels.len(), ChannelId::ALL.len());
        assert_eq!(cfg.channel_dsp.len(), ChannelId::PLAYBACK_CHANNELS.len());
        assert!(!cfg.channels[&ChannelId::Master].linked_output);
    }

    #[test]
    fn unreadable_file_is_set_aside() {
        for (name, bytes) in [
            ("truncated", &br#"{"chatmix": 0.5, "chan"#[..]),
            ("empty", &b""[..]),
            ("binary", &[0xff, 0xfe, 0x00, 0x80][..]),
        ] {
            let tmp = TempDir::new(name);
            fs::write(tmp.file(), bytes).unwrap();

            let loaded = load_config_from(&tmp.file());
            assert_eq!(loaded.config.chatmix, 0.0);
            assert!(!loaded.first_run);
            let kept = loaded.set_aside.expect("unreadable settings must be kept");
            save_config_to(&tmp.file(), &loaded.config).unwrap();
            assert_eq!(fs::read(&kept).unwrap(), bytes, "{name}: original content must survive a save");
        }
    }

    #[test]
    fn a_second_unreadable_file_does_not_replace_the_first() {
        let tmp = TempDir::new("twice");
        fs::write(tmp.file(), b"first").unwrap();
        let a = load_config_from(&tmp.file()).set_aside.unwrap();
        fs::write(tmp.file(), b"second").unwrap();
        let b = load_config_from(&tmp.file()).set_aside.unwrap();
        assert_ne!(a, b);
        assert_eq!(fs::read(a).unwrap(), b"first");
        assert_eq!(fs::read(b).unwrap(), b"second");
    }

    #[test]
    fn first_run_is_reported() {
        let tmp = TempDir::new("first");
        assert!(load_config_from(&tmp.file()).first_run);
        save_config_to(&tmp.file(), &customised()).unwrap();
        let again = load_config_from(&tmp.file());
        assert!(!again.first_run);
        assert_eq!(again.config.chatmix, 0.5);
    }

    #[test]
    fn autostart_follows_the_user_choice() {
        for currently_on in [false, true] {
            for first_run in [false, true] {
                assert!(!resolve_autostart(Some(false), first_run, currently_on));
                assert!(resolve_autostart(Some(true), first_run, currently_on));
            }
            assert!(resolve_autostart(None, true, currently_on), "on for a new installation");
            // Updating from a version that did not store the choice keeps the current state.
            assert_eq!(resolve_autostart(None, false, currently_on), currently_on);
        }
    }

    #[test]
    fn concurrent_saves_stay_readable() {
        let tmp = TempDir::new("race");
        let path = tmp.file();
        std::thread::scope(|s| {
            for t in 0..4 {
                let path = &path;
                s.spawn(move || {
                    let mut cfg = customised();
                    // Different sizes make interleaved writes visible.
                    cfg.clips.output_dir = "x".repeat(t * 5_000);
                    for _ in 0..15 {
                        save_config_to(path, &cfg).unwrap();
                    }
                });
            }
        });
        let loaded = load_config_from(&path);
        assert!(loaded.set_aside.is_none());
        assert_eq!(loaded.config.chatmix, 0.5);
    }
}
