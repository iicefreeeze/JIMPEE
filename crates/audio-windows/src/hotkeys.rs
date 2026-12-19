use audio_core::{ClipsConfig, HotkeyConfig, SoundboardConfig};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyAction {
    ChatMixGame,
    ChatMixChat,
    MicMute,
    MasterMute,
    StreamerModeToggle,
    StopSoundboard,
    SaveReplayClip,
    PlaySoundClip(String),
}

#[cfg(windows)]
fn parse_hotkey(spec: &str) -> Option<(u32, u32)> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_DOWN, VK_LEFT, VK_NUMPAD0,
        VK_RIGHT, VK_UP,
    };

    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut mods = MOD_NOREPEAT.0;
    let mut vk: Option<u32> = None;

    for part in trimmed.split(['+', '-']).map(|s| s.trim().to_uppercase()) {
        match part.as_str() {
            "CTRL" | "CRTL" | "CONTROL" => mods |= MOD_CONTROL.0,
            "ALT" => mods |= MOD_ALT.0,
            "SHIFT" => mods |= MOD_SHIFT.0,
            "WIN" | "SUPER" => mods |= MOD_WIN.0,
            "LEFT" => vk = Some(VK_LEFT.0 as u32),
            "RIGHT" => vk = Some(VK_RIGHT.0 as u32),
            "UP" => vk = Some(VK_UP.0 as u32),
            "DOWN" => vk = Some(VK_DOWN.0 as u32),
            s if s.starts_with("NUMPAD") || s.starts_with("NUM") => {
                let digits = s.trim_start_matches("NUMPAD").trim_start_matches("NUM");
                if let Ok(n) = digits.parse::<u32>() {
                    if n <= 9 {
                        vk = Some(VK_NUMPAD0.0 as u32 + n);
                    }
                }
            }
            s if s.len() == 1 => {
                let ch = s.as_bytes()[0];
                if ch.is_ascii_alphanumeric() {
                    vk = Some(ch as u32);
                }
            }
            s if s.starts_with('F') => {
                if let Ok(n) = s[1..].parse::<u32>() {
                    if (1..=12).contains(&n) {
                        vk = Some(0x70 + (n - 1));
                    }
                }
            }
            _ => {}
        }
    }

    vk.map(|k| (mods, k))
}

pub struct GlobalHotkeyManager {
    stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl GlobalHotkeyManager {
    pub fn start<F>(
        cfg: HotkeyConfig,
        sb_cfg: SoundboardConfig,
        clips_cfg: ClipsConfig,
        on_action: F,
    ) -> Self
    where
        F: Fn(HotkeyAction) + Send + 'static,
    {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = stop_flag.clone();

        let handle = thread::Builder::new()
            .name("jimpee-hotkeys".into())
            .spawn(move || {
                #[cfg(windows)]
                {
                    use windows::Win32::Foundation::HWND;
                    use windows::Win32::UI::Input::KeyboardAndMouse::{
                        RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
                    };
                    use windows::Win32::UI::WindowsAndMessaging::{
                        PeekMessageW, MSG, PM_REMOVE, WM_HOTKEY,
                    };

                    if !cfg.enabled {
                        return;
                    }

                    let mut bindings: Vec<(i32, String, HotkeyAction)> = vec![
                        (1, cfg.chatmix_game.clone(), HotkeyAction::ChatMixGame),
                        (2, cfg.chatmix_chat.clone(), HotkeyAction::ChatMixChat),
                        (3, cfg.mic_mute.clone(), HotkeyAction::MicMute),
                        (4, cfg.master_mute.clone(), HotkeyAction::MasterMute),
                        (5, cfg.streamer_mode.clone(), HotkeyAction::StreamerModeToggle),
                    ];
                    if !sb_cfg.stop_hotkey.trim().is_empty() {
                        bindings.push((6, sb_cfg.stop_hotkey.clone(), HotkeyAction::StopSoundboard));
                    }
                    if !clips_cfg.save_hotkey.trim().is_empty() {
                        bindings.push((7, clips_cfg.save_hotkey.clone(), HotkeyAction::SaveReplayClip));
                    }
                    let mut next_id = 100i32;
                    for clip in &sb_cfg.clips {
                        if !clip.hotkey.trim().is_empty() {
                            bindings.push((
                                next_id,
                                clip.hotkey.clone(),
                                HotkeyAction::PlaySoundClip(clip.id.clone()),
                            ));
                            next_id += 1;
                        }
                    }

                    unsafe {
                        let mut registered_ids = Vec::new();
                        for (id, spec, _) in &bindings {
                            if let Some((mods, vk)) = parse_hotkey(spec) {
                                if RegisterHotKey(
                                    HWND(std::ptr::null_mut()),
                                    *id,
                                    HOT_KEY_MODIFIERS(mods),
                                    vk,
                                )
                                .is_ok()
                                {
                                    registered_ids.push(*id);
                                }
                            }
                        }

                        let mut msg = MSG::default();
                        while !stop_clone.load(Ordering::Relaxed) {
                            while PeekMessageW(
                                &mut msg,
                                HWND(std::ptr::null_mut()),
                                0,
                                0,
                                PM_REMOVE,
                            )
                            .as_bool()
                            {
                                if msg.message == WM_HOTKEY {
                                    let id = msg.wParam.0 as i32;
                                    if let Some((_, _, action)) =
                                        bindings.iter().find(|(bid, _, _)| *bid == id)
                                    {
                                        on_action(action.clone());
                                    }
                                }
                            }
                            thread::sleep(std::time::Duration::from_millis(25));
                        }

                        for id in registered_ids {
                            let _ = UnregisterHotKey(HWND(std::ptr::null_mut()), id);
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = (cfg, sb_cfg, on_action, stop_clone);
                }
            })
            .ok();

        Self { stop_flag, handle }
    }

    pub fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
    }

    pub fn stop(&mut self) {
        self.signal_stop();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for GlobalHotkeyManager {
    fn drop(&mut self) {
        self.stop();
    }
}
