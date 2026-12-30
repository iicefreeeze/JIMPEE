//! Reads a shortcut from the keys themselves: press Ctrl and G, get `"Ctrl+G"`.

use crate::hotkeys::{hotkey_name, modifiers_name, ALT, CTRL, SHIFT, WIN};
use std::cell::RefCell;

/// Where a recording stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedShortcut {
    /// Still listening: the keys held down (`"Ctrl+Alt+"`), and why the last one was refused.
    Listening {
        held: String,
        refused: Option<RefusedKey>,
    },
    /// The keys pressed. Empty when the shortcut must be removed.
    Pressed(String),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusedKey {
    /// Alone, it would stop working everywhere else in Windows.
    NeedsModifier,
    Unsupported,
}

#[derive(Default)]
struct Keys {
    held: u32,
    refused: Option<RefusedKey>,
    /// The key that ends the recording, and what it gives. The recording ends when it is
    /// released, so that nothing else acts on a key that is still down.
    last: Option<(u32, RecordedShortcut)>,
    released: bool,
}

impl Keys {
    /// Takes a key in. `false` when it is not for the recording.
    fn key(&mut self, vk: u32, down: bool) -> bool {
        if let Some((last, _)) = &self.last {
            self.released |= *last == vk && !down;
            return true;
        }
        let modifier = match vk {
            0x10 | 0xA0 | 0xA1 => SHIFT,
            0x11 | 0xA2 | 0xA3 => CTRL,
            0x12 | 0xA4 | 0xA5 => ALT,
            0x5B | 0x5C => WIN,
            _ => 0,
        };
        if modifier != 0 {
            if down {
                self.held |= modifier;
                self.refused = None;
            } else {
                self.held &= !modifier;
            }
            return true;
        }
        const ESCAPE: u32 = 0x1B;
        const BACKSPACE: u32 = 0x08;
        const DELETE: u32 = 0x2E;
        const F4: u32 = 0x73;
        if (self.held, vk) == (ALT, F4) {
            return false;
        }
        if !down {
            return true;
        }
        let end = match (self.held, vk) {
            (0, ESCAPE) => Ok(RecordedShortcut::Cancelled),
            (0, BACKSPACE | DELETE) => Ok(RecordedShortcut::Pressed(String::new())),
            (held, _) => match hotkey_name(held, vk) {
                None => Err(RefusedKey::Unsupported),
                Some(_) if held & !SHIFT == 0 && !works_alone(vk) => Err(RefusedKey::NeedsModifier),
                Some(name) => Ok(RecordedShortcut::Pressed(name)),
            },
        };
        match end {
            Ok(end) => self.last = Some((vk, end)),
            Err(refused) => self.refused = Some(refused),
        }
        true
    }

    fn state(&self) -> RecordedShortcut {
        match &self.last {
            Some((_, end)) if self.released => end.clone(),
            Some((_, RecordedShortcut::Pressed(name))) => RecordedShortcut::Listening {
                held: name.clone(),
                refused: None,
            },
            _ => RecordedShortcut::Listening {
                held: modifiers_name(self.held),
                refused: self.refused,
            },
        }
    }
}

/// Keys that are not needed to type or to move around in a text: the function keys, the numpad,
/// Insert, Pause, Home, End, Page Up and Page Down.
fn works_alone(vk: u32) -> bool {
    matches!(vk, 0x13 | 0x21..=0x24 | 0x2D | 0x60..=0x6F | 0x70..=0x87)
}

struct Listener {
    keys: Keys,
    on_key: Box<dyn Fn()>,
}

thread_local! {
    static LISTENER: RefCell<Option<Listener>> = const { RefCell::new(None) };
}

/// Hands a key to the recording of this thread. `false` when nobody wants it.
pub fn record_key(vk: u32, down: bool) -> bool {
    LISTENER.with_borrow_mut(|listener| {
        listener.as_mut().is_some_and(|listener| {
            let taken = listener.keys.key(vk, down);
            (listener.on_key)();
            taken
        })
    })
}

/// Takes the keys that this thread's windows would get, until dropped. One at a time per thread.
pub struct ShortcutRecorder {
    #[cfg(windows)]
    hook: windows::Win32::UI::WindowsAndMessaging::HHOOK,
}

impl ShortcutRecorder {
    /// `on_key` is called after each key, to look at the [`state`](Self::state) again.
    pub fn start(on_key: impl Fn() + 'static) -> Option<Self> {
        #[cfg(windows)]
        let recorder = {
            use windows::Win32::System::Threading::GetCurrentThreadId;
            use windows::Win32::UI::WindowsAndMessaging::{SetWindowsHookExW, WH_KEYBOARD};
            // Keys as Windows sees them: the interface's own do not tell the numpad's 1 from the
            // other one, and follow the letters printed on an American keyboard.
            let hook = unsafe {
                SetWindowsHookExW(WH_KEYBOARD, Some(on_keyboard), None, GetCurrentThreadId())
            };
            match hook {
                Ok(hook) => Some(Self { hook }),
                Err(e) => {
                    log::warn!("Cannot listen to the keyboard for a shortcut: {e}");
                    None
                }
            }
        };
        #[cfg(not(windows))]
        let recorder = Some(Self {});
        LISTENER.set(recorder.is_some().then(|| Listener {
            keys: Keys::default(),
            on_key: Box::new(on_key),
        }));
        recorder
    }

    pub fn state(&self) -> RecordedShortcut {
        LISTENER.with_borrow(|listener| match listener {
            Some(listener) => listener.keys.state(),
            None => RecordedShortcut::Cancelled,
        })
    }
}

impl Drop for ShortcutRecorder {
    fn drop(&mut self) {
        #[cfg(windows)]
        let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::UnhookWindowsHookEx(self.hook) };
        // Already gone when the whole thread ends
        let _ = LISTENER.try_with(|listener| listener.take());
    }
}

#[cfg(windows)]
unsafe extern "system" fn on_keyboard(
    code: i32,
    key: windows::Win32::Foundation::WPARAM,
    info: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::UI::WindowsAndMessaging::{CallNextHookEx, HC_ACTION};
    // Any other code is a program only looking at what comes next
    let released = info.0 & (1 << 31) != 0;
    if code == HC_ACTION as i32 && record_key(key.0 as u32, !released) {
        return LRESULT(1);
    }
    CallNextHookEx(None, code, key, info)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    const K_CTRL: u32 = 0x11;
    const K_ALT: u32 = 0x12;
    const K_SHIFT: u32 = 0x10;
    const K_ESC: u32 = 0x1B;
    const K_BACKSPACE: u32 = 0x08;
    const K_F4: u32 = 0x73;
    const K_F9: u32 = 0x78;
    const K_NUMPAD1: u32 = 0x61;
    const K_CAPS_LOCK: u32 = 0x14;
    const K_G: u32 = 'G' as u32;

    fn listening(held: &str, refused: Option<RefusedKey>) -> RecordedShortcut {
        RecordedShortcut::Listening {
            held: held.into(),
            refused,
        }
    }

    fn pressed(keys: &str) -> RecordedShortcut {
        RecordedShortcut::Pressed(keys.into())
    }

    #[test]
    fn keys_pressed_together_become_the_shortcut() {
        let mut keys = Keys::default();
        assert_eq!(keys.state(), listening("", None));
        assert!(keys.key(K_CTRL, true));
        assert_eq!(keys.state(), listening("Ctrl+", None));
        assert!(keys.key(K_ALT, true));
        assert_eq!(keys.state(), listening("Ctrl+Alt+", None));
        assert!(keys.key(K_ALT, false));
        assert!(keys.key(K_G, true));
        // Held down, Windows repeats it: nothing must act on it before it is released
        assert!(keys.key(K_G, true));
        assert_eq!(keys.state(), listening("Ctrl+G", None));
        assert!(keys.key(K_CTRL, false));
        assert_eq!(keys.state(), listening("Ctrl+G", None));
        assert!(keys.key(K_G, false));
        assert_eq!(keys.state(), pressed("Ctrl+G"));
    }

    #[test]
    fn keys_you_type_with_need_a_modifier() {
        let mut keys = Keys::default();
        assert!(keys.key(K_G, true) && keys.key(K_G, false));
        let alone = Some(RefusedKey::NeedsModifier);
        assert_eq!(keys.state(), listening("", alone));
        assert!(keys.key(K_SHIFT, true) && keys.key(K_G, true) && keys.key(K_G, false));
        assert_eq!(keys.state(), listening("Shift+", alone));
        assert!(keys.key(K_CTRL, true));
        assert_eq!(keys.state(), listening("Ctrl+Shift+", None));
        assert!(keys.key(K_G, true) && keys.key(K_G, false));
        assert_eq!(keys.state(), pressed("Ctrl+Shift+G"));
    }

    #[test]
    fn function_and_numpad_keys_work_alone() {
        for (vk, name) in [(K_F9, "F9"), (K_NUMPAD1, "Numpad1")] {
            let mut keys = Keys::default();
            assert!(keys.key(vk, true) && keys.key(vk, false));
            assert_eq!(keys.state(), pressed(name));
        }
    }

    #[test]
    fn escape_cancels_and_backspace_removes() {
        for (vk, end) in [
            (K_ESC, RecordedShortcut::Cancelled),
            (K_BACKSPACE, pressed("")),
        ] {
            let mut keys = Keys::default();
            assert!(keys.key(vk, true));
            assert_eq!(keys.state(), listening("", None));
            assert!(keys.key(vk, false));
            assert_eq!(keys.state(), end);
        }
        let mut keys = Keys::default();
        assert!(keys.key(K_CTRL, true) && keys.key(K_BACKSPACE, true));
        assert!(keys.key(K_BACKSPACE, false));
        assert_eq!(keys.state(), pressed("Ctrl+Backspace"));
    }

    #[test]
    fn keys_no_shortcut_can_use_are_refused() {
        let mut keys = Keys::default();
        assert!(keys.key(K_CTRL, true) && keys.key(K_CAPS_LOCK, true));
        let state = listening("Ctrl+", Some(RefusedKey::Unsupported));
        assert_eq!(keys.state(), state);
    }

    #[test]
    fn alt_f4_still_closes_the_window() {
        let mut keys = Keys::default();
        assert!(keys.key(K_ALT, true));
        assert!(!keys.key(K_F4, true));
        assert_eq!(keys.state(), listening("Alt+", None));
    }
}

#[cfg(test)]
mod lifetime_tests {
    use super::*;

    thread_local! {
        static KEPT: RefCell<Option<ShortcutRecorder>> = const { RefCell::new(None) };
    }

    /// JIMPEE closing while a box listens. The recorder outlives what it writes to, and a panic
    /// there would abort the program.
    #[test]
    fn a_thread_can_end_while_it_listens() {
        let listened = std::thread::spawn(|| {
            KEPT.with_borrow_mut(|kept| *kept = ShortcutRecorder::start(|| {}));
            record_key(0x11, true)
        });
        assert!(listened.join().unwrap());
    }
}
