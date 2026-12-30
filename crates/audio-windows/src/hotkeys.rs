use audio_core::{ClipsConfig, HotkeyConfig, SoundboardConfig};
use parking_lot::Mutex;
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

pub(crate) const ALT: u32 = 1;
pub(crate) const CTRL: u32 = 2;
pub(crate) const SHIFT: u32 = 4;
pub(crate) const WIN: u32 = 8;

/// The modifiers held, the way they start a shortcut: `"Ctrl+Alt+"`.
pub(crate) fn modifiers_name(mods: u32) -> String {
    [
        (CTRL, "Ctrl+"),
        (ALT, "Alt+"),
        (SHIFT, "Shift+"),
        (WIN, "Win+"),
    ]
    .iter()
    .filter(|(modifier, _)| mods & modifier != 0)
    .map(|(_, name)| *name)
    .collect()
}

/// The name of a shortcut, the way [`parse_hotkey`] reads it back. `None` for a key that no
/// shortcut can use.
#[cfg(windows)]
pub fn hotkey_name(mods: u32, vk: u32) -> Option<String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MapVirtualKeyW, MAPVK_VK_TO_CHAR, MOD_NOREPEAT, VK_ADD, VK_BACK, VK_DECIMAL, VK_DELETE,
        VK_DIVIDE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_INSERT, VK_LEFT, VK_MULTIPLY, VK_NEXT,
        VK_OEM_MINUS, VK_OEM_PLUS, VK_PAUSE, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SPACE, VK_SUBTRACT,
        VK_TAB, VK_UP,
    };

    const NAMES: [(u16, &str); 23] = [
        (VK_LEFT.0, "Left"),
        (VK_RIGHT.0, "Right"),
        (VK_UP.0, "Up"),
        (VK_DOWN.0, "Down"),
        (VK_SPACE.0, "Space"),
        (VK_TAB.0, "Tab"),
        (VK_RETURN.0, "Enter"),
        (VK_ESCAPE.0, "Esc"),
        (VK_BACK.0, "Backspace"),
        (VK_INSERT.0, "Insert"),
        (VK_DELETE.0, "Delete"),
        (VK_HOME.0, "Home"),
        (VK_END.0, "End"),
        (VK_PRIOR.0, "PageUp"),
        (VK_NEXT.0, "PageDown"),
        (VK_PAUSE.0, "Pause"),
        (VK_OEM_MINUS.0, "-"),
        (VK_OEM_PLUS.0, "="),
        (VK_MULTIPLY.0, "Numpad*"),
        (VK_SUBTRACT.0, "Numpad-"),
        (VK_DIVIDE.0, "Numpad/"),
        (VK_DECIMAL.0, "Numpad."),
        (VK_ADD.0, "NumpadAdd"),
    ];

    let key = match vk {
        0x30..=0x39 | 0x41..=0x5A => char::from(vk as u8).to_string(),
        0x60..=0x69 => format!("Numpad{}", vk - 0x60),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        _ => match NAMES.iter().find(|(named, _)| *named as u32 == vk) {
            Some((_, name)) => name.to_string(),
            // What it types on this keyboard. The top bit marks a dead key.
            None => {
                let typed = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_CHAR) } & 0x7FFF_FFFF;
                char::from_u32(typed)
                    .filter(|c| !c.is_control())?
                    .to_string()
            }
        },
    };
    let mods = (mods & (ALT | CTRL | SHIFT | WIN)) | MOD_NOREPEAT.0;
    let name = modifiers_name(mods) + &key;
    (parse_hotkey(&name) == Some((mods, vk))).then_some(name)
}

#[cfg(not(windows))]
pub fn hotkey_name(_mods: u32, _vk: u32) -> Option<String> {
    None
}

/// The key that types this character on this keyboard, with no modifier.
#[cfg(windows)]
fn key_typing(text: &str) -> Option<u32> {
    use windows::Win32::UI::Input::KeyboardAndMouse::VkKeyScanW;
    let mut units = text.encode_utf16();
    let (Some(unit), None) = (units.next(), units.next()) else {
        return None;
    };
    // The key in the low byte, the modifiers it needs in the high one; -1 when there is none
    let scan = unsafe { VkKeyScanW(unit) };
    (0..=0xFF).contains(&scan).then_some(scan as u32)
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
            s if s.len() == 1 && s.as_bytes()[0].is_ascii_alphanumeric() => {
                vk = Some(s.as_bytes()[0] as u32);
            }
            s if s.starts_with('F') => {
                if let Ok(n) = s[1..].parse::<u32>() {
                    if (1..=24).contains(&n) {
                        vk = Some(VK_F1.0 as u32 + (n - 1));
                    }
                }
            }
            _ => vk = Some(key_typing(raw.trim())?),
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

/// Whether the save and bookmark shortcuts are of any use right now.
///
/// A global shortcut is taken away from every other program, so these two belong to JIMPEE only
/// while there is a clip to save.
#[derive(Default)]
pub struct ClipHotkeyGate {
    active: AtomicBool,
    /// The thread that owns the shortcuts, or 0
    listener: Mutex<u32>,
    taken: Mutex<Vec<String>>,
}

impl ClipHotkeyGate {
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub(crate) fn set_active(&self, active: bool) {
        if self.active.swap(active, Ordering::AcqRel) != active {
            // Under the lock: a thread that starts listening now reads `active` after this
            let listener = self.listener.lock();
            tell_thread(*listener, GATE_CHANGED);
        }
    }

    /// The clip shortcuts another program already owned the last time JIMPEE asked for them.
    pub fn taken(&self) -> Vec<String> {
        self.taken.lock().clone()
    }

    fn lets_through(&self, action: &HotkeyAction) -> bool {
        self.is_active() || !is_clip_action(action)
    }
}

fn is_clip_action(action: &HotkeyAction) -> bool {
    matches!(
        action,
        HotkeyAction::SaveReplayClip | HotkeyAction::ClipBookmark
    )
}

/// `WM_APP`: the gate opened or closed.
const GATE_CHANGED: u32 = 0x8000;
#[cfg(windows)]
const QUIT: u32 = windows::Win32::UI::WindowsAndMessaging::WM_QUIT;
#[cfg(not(windows))]
const QUIT: u32 = 0x0012;

fn tell_thread(thread_id: u32, message: u32) {
    if thread_id == 0 {
        return;
    }
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW;
        let _ = PostThreadMessageW(thread_id, message, WPARAM(0), LPARAM(0));
    }
    #[cfg(not(windows))]
    let _ = message;
}

/// The shortcuts held by the current thread; given back when dropped.
#[cfg(windows)]
#[derive(Default)]
struct HeldShortcuts(Vec<i32>);

#[cfg(windows)]
impl HeldShortcuts {
    /// Asks Windows for these keys. `false` when another program has them.
    fn take(&mut self, id: i32, keys: &str) -> bool {
        use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, HOT_KEY_MODIFIERS};
        if self.0.contains(&id) {
            return true;
        }
        let Some((mods, vk)) = parse_hotkey(keys) else {
            log::warn!("Could not parse global hotkey spec '{keys}'");
            return true;
        };
        match unsafe { RegisterHotKey(None, id, HOT_KEY_MODIFIERS(mods), vk) } {
            Ok(()) => {
                self.0.push(id);
                true
            }
            Err(e) => {
                log::warn!("Failed to register global hotkey '{keys}' (id={id}): {e}");
                false
            }
        }
    }

    fn give_back(&mut self, id: i32) {
        use windows::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey;
        if let Some(at) = self.0.iter().position(|held| *held == id) {
            self.0.swap_remove(at);
            let _ = unsafe { UnregisterHotKey(None, id) };
        }
    }
}

#[cfg(windows)]
impl Drop for HeldShortcuts {
    fn drop(&mut self) {
        while let Some(id) = self.0.last().copied() {
            self.give_back(id);
        }
    }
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
        clip_gate: Arc<ClipHotkeyGate>,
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
                    use windows::Win32::System::Threading::GetCurrentThreadId;
                    use windows::Win32::UI::WindowsAndMessaging::{
                        GetMessageW, PeekMessageW, MSG, PM_NOREMOVE, WM_HOTKEY,
                    };

                    let bindings = collect_hotkey_bindings(&cfg, &sb_cfg, &clips_cfg);
                    let (for_clips, others): (Vec<_>, Vec<_>) = bindings
                        .iter()
                        .partition(|(_, _, action)| is_clip_action(action));
                    if bindings.is_empty() {
                        clip_gate.taken.lock().clear();
                        return;
                    }

                    // Force thread message queue creation BEFORE publishing tid so
                    // signal_stop() and the gate can never talk to a thread without one.
                    let mut msg = MSG::default();
                    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
                    let tid = unsafe { GetCurrentThreadId() };
                    tid_clone.store(tid, Ordering::Release);
                    if stop_clone.load(Ordering::Acquire) {
                        return;
                    }

                    let mut held = HeldShortcuts::default();
                    for (id, keys, _) in others {
                        held.take(*id, keys);
                    }
                    if held.0.is_empty() && for_clips.is_empty() {
                        clip_gate.taken.lock().clear();
                        return;
                    }

                    *clip_gate.listener.lock() = tid;
                    // Asked for once even when closed, to know at once if someone else has them
                    let mut ask = true;
                    // Blocking GetMessageW: 0% idle CPU, <1ms latency, instant WM_QUIT exit.
                    while !stop_clone.load(Ordering::Acquire) {
                        if ask || clip_gate.is_active() {
                            let mut taken = Vec::new();
                            for (id, keys, _) in &for_clips {
                                if !held.take(*id, keys) {
                                    taken.push(keys.trim().to_string());
                                }
                            }
                            *clip_gate.taken.lock() = taken;
                            ask = false;
                        }
                        for (id, _, action) in &for_clips {
                            if !clip_gate.lets_through(action) {
                                held.give_back(*id);
                            }
                        }

                        // Until the gate changes
                        loop {
                            let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                            if ret.0 <= 0 || msg.message == GATE_CHANGED {
                                break;
                            }
                            if msg.message == WM_HOTKEY {
                                let pressed = msg.wParam.0 as i32;
                                if let Some((_, _, action)) =
                                    bindings.iter().find(|(id, _, _)| *id == pressed)
                                {
                                    on_action(action.clone());
                                }
                            }
                        }
                    }

                    let mut listener = clip_gate.listener.lock();
                    if *listener == tid {
                        *listener = 0;
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = (
                        cfg, sb_cfg, clips_cfg, clip_gate, on_action, stop_clone, tid_clone,
                    );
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
        tell_thread(self.thread_id.load(Ordering::Acquire), QUIT);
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

    #[cfg(windows)]
    #[test]
    fn hotkey_names_are_the_ones_the_settings_show() {
        let clean = |spec: &str| parse_hotkey(spec).and_then(|(mods, vk)| hotkey_name(mods, vk));
        let hk = HotkeyConfig::default();
        let clips = ClipsConfig::default();
        for spec in [
            hk.chatmix_game.as_str(),
            &hk.chatmix_chat,
            &hk.mic_mute,
            &hk.master_mute,
            &hk.streamer_mode,
            &SoundboardConfig::default().stop_hotkey,
            &clips.save_hotkey,
            &clips.bookmark_hotkey,
            "F13",
            "Numpad1",
            "NumpadAdd",
            "Numpad-",
            "Ctrl+-",
            "Win+PageUp",
        ] {
            assert_eq!(clean(spec).as_deref(), Some(spec));
        }
        assert_eq!(clean("crtl+g").as_deref(), Some("Ctrl+G"));
        assert_eq!(
            clean("shift + alt+pgdn").as_deref(),
            Some("Alt+Shift+PageDown")
        );
    }

    #[cfg(windows)]
    #[test]
    fn symbol_keys_of_this_keyboard_can_be_used() {
        const COMMA: u32 = 0xBC;
        assert_eq!(hotkey_name(CTRL, COMMA).as_deref(), Some("Ctrl+,"));
        assert_eq!(parse_hotkey("Ctrl+,").map(|(_, vk)| vk), Some(COMMA));
        const CAPS_LOCK: u32 = 0x14;
        assert_eq!(hotkey_name(CTRL, CAPS_LOCK), None);
    }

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
            && spec == "Ctrl+G"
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

    #[test]
    fn clip_shortcuts_follow_the_gate() {
        let bindings = collect_hotkey_bindings(
            &HotkeyConfig {
                enabled: true,
                ..Default::default()
            },
            &SoundboardConfig {
                stop_hotkey: "Ctrl+Alt+S".into(),
                ..Default::default()
            },
            &ClipsConfig::default(),
        );
        let gate = ClipHotkeyGate::default();
        let wanted = |gate: &ClipHotkeyGate| -> Vec<i32> {
            bindings
                .iter()
                .filter(|(_, _, action)| gate.lets_through(action))
                .map(|(id, _, _)| *id)
                .collect()
        };
        assert_eq!(wanted(&gate), [1, 2, 3, 4, 5, 6]);
        gate.set_active(true);
        assert_eq!(wanted(&gate), [1, 2, 3, 4, 5, 6, 7, 8]);
        gate.set_active(false);
        assert_eq!(wanted(&gate), [1, 2, 3, 4, 5, 6]);
    }

    /// Takes the keys the way another program would; `None` when they already belong to someone.
    #[cfg(windows)]
    struct OtherProgram(i32);

    #[cfg(windows)]
    impl OtherProgram {
        fn take(keys: &str) -> Option<Self> {
            use std::sync::atomic::AtomicI32;
            use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, HOT_KEY_MODIFIERS};
            use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, MSG, PM_NOREMOVE};
            static NEXT: AtomicI32 = AtomicI32::new(0x5000);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            // Wine cannot give a shortcut back to a thread without a message queue
            let _ = unsafe { PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE) };
            let (mods, vk) = parse_hotkey(keys).unwrap();
            unsafe { RegisterHotKey(None, id, HOT_KEY_MODIFIERS(mods), vk) }
                .ok()
                .map(|()| Self(id))
        }

        fn can_take(keys: &str) -> bool {
            Self::take(keys).is_some()
        }
    }

    #[cfg(windows)]
    impl Drop for OtherProgram {
        fn drop(&mut self) {
            use windows::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey;
            let _ = unsafe { UnregisterHotKey(None, self.0) };
        }
    }

    /// Time for the shortcut thread to take its keys. Trying them sooner could make it fail.
    #[cfg(windows)]
    fn let_it_register() {
        thread::sleep(std::time::Duration::from_millis(500));
    }

    #[cfg(windows)]
    fn wait_until(what: &str, ready: impl Fn() -> bool) {
        let start = std::time::Instant::now();
        while !ready() {
            assert!(start.elapsed().as_secs() < 5, "never got to: {what}");
            thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[cfg(windows)]
    #[test]
    fn gate_registers_and_releases_the_real_shortcut() {
        const SAVE: &str = "Ctrl+Alt+Shift+F21";
        const MARK: &str = "Ctrl+Alt+Shift+F22";
        let gate = Arc::new(ClipHotkeyGate::default());
        let start = |gate: &Arc<ClipHotkeyGate>| {
            GlobalHotkeyManager::start(
                HotkeyConfig {
                    enabled: false,
                    ..Default::default()
                },
                SoundboardConfig {
                    stop_hotkey: String::new(),
                    ..Default::default()
                },
                ClipsConfig {
                    save_hotkey: SAVE.into(),
                    bookmark_hotkey: MARK.into(),
                    ..Default::default()
                },
                gate.clone(),
                |_| {},
            )
        };

        // Owned by another program: said before any game is open
        let Some(other) = OtherProgram::take(SAVE) else {
            eprintln!("skipped: no global shortcuts in this session");
            return;
        };
        let mut manager = start(&gate);
        wait_until("taken is known", || gate.taken() == [SAVE]);
        wait_until("bookmark given back", || OtherProgram::can_take(MARK));

        gate.set_active(true);
        let_it_register();
        assert!(!OtherProgram::can_take(MARK));
        assert_eq!(gate.taken(), [SAVE]);

        gate.set_active(false);
        wait_until("bookmark off", || OtherProgram::can_take(MARK));

        // The other program is gone by the next game
        drop(other);
        gate.set_active(true);
        wait_until("no longer taken", || gate.taken().is_empty());
        assert!(!OtherProgram::can_take(SAVE));

        // New settings while a game is open: the shortcuts come back at once
        manager.stop();
        assert!(OtherProgram::can_take(SAVE));
        let manager = start(&gate);
        let_it_register();
        assert!(!OtherProgram::can_take(SAVE));
        drop(manager);
        assert!(OtherProgram::can_take(SAVE) && OtherProgram::can_take(MARK));
    }
}
