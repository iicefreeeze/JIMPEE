use audio_core::{ClipsConfig, HotkeyConfig, SoundboardConfig};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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
    ClipBookmark,
    PlaySoundClip(String),
}

/// Parses a hotkey string such as `"Ctrl+Alt+S"`, `"F13"`, `"Ctrl+-"`, or `"Numpad1"` into
/// Windows `(modifiers, virtual_key)` values.
#[cfg(windows)]
pub fn parse_hotkey(spec: &str) -> Option<(u32, u32)> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_ADD, VK_BACK, VK_DECIMAL,
        VK_DELETE, VK_DIVIDE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME, VK_INSERT, VK_LEFT,
        VK_MULTIPLY, VK_NEXT, VK_NUMPAD0, VK_OEM_MINUS, VK_OEM_PLUS, VK_PAUSE, VK_PRIOR, VK_RETURN,
        VK_RIGHT, VK_SPACE, VK_SUBTRACT, VK_TAB, VK_UP,
    };

    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut mods = MOD_NOREPEAT.0;
    let mut vk: Option<u32> = None;

    for raw in trimmed.split('+') {
        let part = raw.trim().to_uppercase();
        if part.is_empty() {
            continue;
        }
        match part.as_str() {
            "CTRL" | "CRTL" | "CONTROL" => mods |= MOD_CONTROL.0,
            "ALT" => mods |= MOD_ALT.0,
            "SHIFT" => mods |= MOD_SHIFT.0,
            "WIN" | "SUPER" => mods |= MOD_WIN.0,
            "LEFT" => vk = Some(VK_LEFT.0 as u32),
            "RIGHT" => vk = Some(VK_RIGHT.0 as u32),
            "UP" => vk = Some(VK_UP.0 as u32),
            "DOWN" => vk = Some(VK_DOWN.0 as u32),
            "SPACE" => vk = Some(VK_SPACE.0 as u32),
            "TAB" => vk = Some(VK_TAB.0 as u32),
            "ENTER" | "RETURN" => vk = Some(VK_RETURN.0 as u32),
            "ESC" | "ESCAPE" => vk = Some(VK_ESCAPE.0 as u32),
            "BACKSPACE" | "BACK" => vk = Some(VK_BACK.0 as u32),
            "INSERT" | "INS" => vk = Some(VK_INSERT.0 as u32),
            "DELETE" | "DEL" => vk = Some(VK_DELETE.0 as u32),
            "HOME" => vk = Some(VK_HOME.0 as u32),
            "END" => vk = Some(VK_END.0 as u32),
            "PAGEUP" | "PGUP" => vk = Some(VK_PRIOR.0 as u32),
            "PAGEDOWN" | "PGDN" => vk = Some(VK_NEXT.0 as u32),
            "PAUSE" => vk = Some(VK_PAUSE.0 as u32),
            "-" | "MINUS" => vk = Some(VK_OEM_MINUS.0 as u32),
            "=" | "PLUS" | "EQUALS" => vk = Some(VK_OEM_PLUS.0 as u32),
            "NUMPAD*" | "NUM*" | "MULTIPLY" => vk = Some(VK_MULTIPLY.0 as u32),
            "NUMPAD-" | "NUM-" | "SUBTRACT" => vk = Some(VK_SUBTRACT.0 as u32),
            "NUMPAD/" | "NUM/" | "DIVIDE" => vk = Some(VK_DIVIDE.0 as u32),
            "NUMPAD." | "NUM." | "DECIMAL" => vk = Some(VK_DECIMAL.0 as u32),
            "NUMPADADD" | "ADD" => vk = Some(VK_ADD.0 as u32),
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
                    if (1..=24).contains(&n) {
                        vk = Some(VK_F1.0 as u32 + (n - 1));
                    }
                }
            }
            _ => return None,
        }
    }

    vk.map(|k| (mods, k))
}

#[cfg(not(windows))]
pub fn parse_hotkey(_spec: &str) -> Option<(u32, u32)> {
    None
}

/// Collects global hotkey bindings from mixer, soundboard, and clips configurations.
/// Only mixer hotkeys are gated on `cfg.enabled`; Soundboard and Clips hotkeys (including
/// `ClipBookmark`) remain active independently.
pub(crate) fn collect_hotkey_bindings(
    cfg: &HotkeyConfig,
    sb_cfg: &SoundboardConfig,
    clips_cfg: &ClipsConfig,
) -> Vec<(i32, String, HotkeyAction)> {
    let mut bindings: Vec<(i32, String, HotkeyAction)> = Vec::new();
    if cfg.enabled {
        bindings.push((1, cfg.chatmix_game.clone(), HotkeyAction::ChatMixGame));
        bindings.push((2, cfg.chatmix_chat.clone(), HotkeyAction::ChatMixChat));
        bindings.push((3, cfg.mic_mute.clone(), HotkeyAction::MicMute));
        bindings.push((4, cfg.master_mute.clone(), HotkeyAction::MasterMute));
        bindings.push((
            5,
            cfg.streamer_mode.clone(),
            HotkeyAction::StreamerModeToggle,
        ));
    }
    if !sb_cfg.stop_hotkey.trim().is_empty() {
        bindings.push((6, sb_cfg.stop_hotkey.clone(), HotkeyAction::StopSoundboard));
    }
    if !clips_cfg.save_hotkey.trim().is_empty() {
        bindings.push((
            7,
            clips_cfg.save_hotkey.clone(),
            HotkeyAction::SaveReplayClip,
        ));
    }
    if !clips_cfg.bookmark_hotkey.trim().is_empty() {
        bindings.push((
            8,
            clips_cfg.bookmark_hotkey.clone(),
            HotkeyAction::ClipBookmark,
        ));
    }
    let mut next_id = 100i32;
    for clip in &sb_cfg.clips {
        if !clip.hotkey.trim().is_empty() && next_id <= 0xBFFF {
            bindings.push((
                next_id,
                clip.hotkey.clone(),
                HotkeyAction::PlaySoundClip(clip.id.clone()),
            ));
            next_id += 1;
        }
    }
    bindings
}

pub struct GlobalHotkeyManager {
    stop_flag: Arc<AtomicBool>,
    thread_id: Arc<AtomicU32>,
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
        let thread_id = Arc::new(AtomicU32::new(0));
        let tid_clone = thread_id.clone();

        let handle = thread::Builder::new()
            .name("jimpee-hotkeys".into())
            .spawn(move || {
                #[cfg(windows)]
                {
                    use windows::Win32::Foundation::HWND;
                    use windows::Win32::System::Threading::GetCurrentThreadId;
                    use windows::Win32::UI::Input::KeyboardAndMouse::{
                        RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
                    };
                    use windows::Win32::UI::WindowsAndMessaging::{
                        GetMessageW, PeekMessageW, MSG, PM_NOREMOVE, WM_HOTKEY,
                    };

                    let bindings = collect_hotkey_bindings(&cfg, &sb_cfg, &clips_cfg);

                    if bindings.is_empty() {
                        return;
                    }

                    unsafe {
                        // Force thread message queue creation BEFORE publishing tid so
                        // PostThreadMessageW(WM_QUIT) from signal_stop() can never race.
                        let mut msg = MSG::default();
                        let _ = PeekMessageW(
                            &mut msg,
                            HWND(std::ptr::null_mut()),
                            0,
                            0,
                            PM_NOREMOVE,
                        );
                        tid_clone.store(GetCurrentThreadId(), Ordering::Release);

                        if stop_clone.load(Ordering::Acquire) {
                            return;
                        }

                        let mut registered_ids = Vec::new();
                        for (id, spec, _) in &bindings {
                            if let Some((mods, vk)) = parse_hotkey(spec) {
                                match RegisterHotKey(
                                    HWND(std::ptr::null_mut()),
                                    *id,
                                    HOT_KEY_MODIFIERS(mods),
                                    vk,
                                ) {
                                    Ok(()) => registered_ids.push(*id),
                                    Err(e) => {
                                        log::warn!(
                                            "Failed to register global hotkey '{spec}' (id={id}): {e}"
                                        );
                                    }
                                }
                            } else if !spec.trim().is_empty() {
                                log::warn!("Could not parse global hotkey spec '{spec}'");
                            }
                        }

                        if registered_ids.is_empty() {
                            return;
                        }

                        // Blocking GetMessageW: 0% idle CPU, <1ms latency, instant WM_QUIT exit.
                        while !stop_clone.load(Ordering::Acquire) {
                            let ret = GetMessageW(&mut msg, HWND(std::ptr::null_mut()), 0, 0);
                            if ret.0 <= 0 {
                                break;
                            }
                            if msg.message == WM_HOTKEY {
                                let id = msg.wParam.0 as i32;
                                if let Some((_, _, action)) =
                                    bindings.iter().find(|(bid, _, _)| *bid == id)
                                {
                                    on_action(action.clone());
                                }
                            }
                        }

                        for id in registered_ids {
                            let _ = UnregisterHotKey(HWND(std::ptr::null_mut()), id);
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = (cfg, sb_cfg, clips_cfg, on_action, stop_clone, tid_clone);
                }
            })
            .ok();

        Self {
            stop_flag,
            thread_id,
            handle,
        }
    }

    pub fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        #[cfg(windows)]
        {
            let tid = self.thread_id.load(Ordering::Acquire);
            if tid != 0 {
                unsafe {
                    use windows::Win32::Foundation::{LPARAM, WPARAM};
                    use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_bookmark_hotkey_registers_even_when_mixer_hotkeys_disabled() {
        let hk = HotkeyConfig {
            enabled: false,
            ..Default::default()
        };
        let sb = SoundboardConfig::default();
        let clips = ClipsConfig::default();

        let bindings = collect_hotkey_bindings(&hk, &sb, &clips);
        assert!(
            !bindings
                .iter()
                .any(|(_, _, a)| matches!(a, HotkeyAction::MicMute | HotkeyAction::MasterMute)),
            "mixer hotkeys must stay disabled when cfg.enabled is false"
        );
        assert!(bindings.iter().any(|(id, spec, a)| *id == 7
            && spec == "Alt+F10"
            && *a == HotkeyAction::SaveReplayClip));
        assert!(bindings.iter().any(|(id, spec, a)| {
            *id == 8 && spec == "Ctrl+Alt+F9" && *a == HotkeyAction::ClipBookmark
        }));

        #[cfg(windows)]
        assert!(
            parse_hotkey(&clips.bookmark_hotkey).is_some(),
            "default bookmark hotkey must parse on Windows"
        );

        let empty_clips = ClipsConfig {
            bookmark_hotkey: "   ".into(),
            ..Default::default()
        };
        let b2 = collect_hotkey_bindings(&hk, &sb, &empty_clips);
        assert!(
            !b2.iter().any(|(_, _, a)| *a == HotkeyAction::ClipBookmark),
            "blank bookmark_hotkey must not register"
        );
    }
}
