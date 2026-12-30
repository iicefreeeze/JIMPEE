//! A box that shows a keyboard shortcut. Click it, press the keys, and it takes them.

use crate::theme::*;
use audio_core::JimpeeConfig;
use audio_windows::{hotkey_name, parse_hotkey, RecordedShortcut, RefusedKey, ShortcutRecorder};
use eframe::egui::{
    self, pos2, vec2, CornerRadius, CursorIcon, FontId, Id, Rect, RichText, Sense, Stroke,
    TextWrapMode, Ui, WidgetInfo, WidgetText, WidgetType,
};
use std::cell::RefCell;

/// The box that is listening.
struct Listening {
    field: Id,
    recorder: ShortcutRecorder,
    /// Drawn since the last call to [`is_listening`]
    shown: bool,
}

thread_local! {
    static LISTENING: RefCell<Option<Listening>> = const { RefCell::new(None) };
}

/// Shows `shortcut` and lets the user press another. Returns `true` when it changed.
pub fn shortcut_field(ui: &mut Ui, id_salt: &str, shortcut: &mut String, width: f32) -> bool {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 24.0), Sense::hover());
    let id = Id::new(("shortcut_field", id_salt));
    let resp = ui.interact(rect, id, Sense::click());

    let mut state = LISTENING.with_borrow_mut(|listening| {
        listening.as_mut().filter(|l| l.field == id).map(|l| {
            l.shown = true;
            l.recorder.state()
        })
    });
    let mut changed = false;
    if let Some(RecordedShortcut::Pressed(keys)) = &state {
        changed = shortcut != keys;
        shortcut.clone_from(keys);
    }
    let ended = matches!(
        state,
        Some(RecordedShortcut::Pressed(_) | RecordedShortcut::Cancelled)
    );
    if ended || (state.is_some() && (resp.clicked() || resp.clicked_elsewhere())) {
        LISTENING.set(None);
        state = None;
        ui.ctx().request_repaint();
    } else if state.is_none() && resp.clicked() {
        // The other box, if any, must let go of the keyboard first
        LISTENING.set(None);
        let ctx = ui.ctx().clone();
        if let Some(recorder) = ShortcutRecorder::start(move || ctx.request_repaint()) {
            state = Some(recorder.state());
            LISTENING.set(Some(Listening {
                field: id,
                recorder,
                shown: true,
            }));
            ui.ctx().request_repaint();
        }
    }

    let remove =
        Rect::from_center_size(pos2(rect.right() - 12.0, rect.center().y), vec2(20.0, 20.0));
    let can_remove = state.is_none() && !shortcut.trim().is_empty();
    let mut on_cross = false;
    if can_remove {
        let cross = ui
            .interact(remove, id.with("remove"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(RichText::new("Remove this shortcut").size(11.8));
        cross.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, "Remove this shortcut"));
        on_cross = cross.hovered();
        if cross.clicked() {
            shortcut.clear();
            changed = true;
        }
    }

    let (text, color) = match &state {
        Some(RecordedShortcut::Listening { refused, held }) => match refused {
            Some(RefusedKey::NeedsModifier) => ("Add Ctrl or Alt".to_string(), ACCENT_AMBER),
            Some(RefusedKey::Unsupported) => ("Key not supported".to_string(), ACCENT_AMBER),
            None if held.is_empty() => ("Press the keys...".to_string(), TEXT_SECONDARY),
            None if held.ends_with('+') => (format!("{held}..."), TEXT_PRIMARY),
            None => (held.clone(), TEXT_PRIMARY),
        },
        _ if shortcut.trim().is_empty() => ("Not set".to_string(), TEXT_MUTED),
        // Typed in an older version, and never worked
        _ if parse_hotkey(shortcut).is_none() => (shortcut.clone(), ACCENT_AMBER),
        _ => (shortcut.clone(), TEXT_PRIMARY),
    };
    resp.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, &text));

    if ui.is_rect_visible(rect) {
        let border = if state.is_some() {
            ACCENT_BLUE
        } else if resp.hovered() || on_cross {
            BORDER_STRONG
        } else {
            BORDER_SUBTLE
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(7),
            BG_WELL,
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        let right = if can_remove {
            remove.left()
        } else {
            rect.right() - 8.0
        };
        let left = rect.left() + 8.0;
        // The theme's own color would win over one given when painting
        let text = RichText::new(text).size(12.0).color(color);
        let galley = WidgetText::from(text).into_galley(
            ui,
            Some(TextWrapMode::Truncate),
            right - left,
            FontId::proportional(12.0),
        );
        let top = rect.center().y - galley.size().y / 2.0;
        ui.painter().galley(pos2(left, top), galley, color);
        if can_remove {
            let stroke = Stroke::new(1.3_f32, if on_cross { TEXT_PRIMARY } else { TEXT_MUTED });
            for side in [-3.5, 3.5] {
                let c = remove.center();
                ui.painter()
                    .line_segment([c + vec2(-3.5, side), c + vec2(3.5, -side)], stroke);
            }
        }
    }
    if state.is_none() {
        resp.on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(RichText::new("Click, then press the keys you want.").size(11.8));
    }
    changed
}

/// To call before each frame: tells whether a box is listening, and stops it when it is no
/// longer on screen or when JIMPEE is not in front.
pub fn is_listening(in_front: bool) -> bool {
    LISTENING.with_borrow_mut(|listening| {
        if let Some(l) = listening.as_mut() {
            if in_front && l.shown {
                l.shown = false;
            } else {
                *listening = None;
            }
        }
        listening.is_some()
    })
}

/// Writes the shortcuts of the settings the way the boxes do ("crtl+g" becomes "Ctrl+G").
pub fn tidy_shortcuts(cfg: &mut JimpeeConfig) {
    let hotkeys = &mut cfg.hotkeys;
    let sounds = cfg.soundboard.clips.iter_mut().map(|c| &mut c.hotkey);
    for shortcut in [
        &mut hotkeys.chatmix_game,
        &mut hotkeys.chatmix_chat,
        &mut hotkeys.mic_mute,
        &mut hotkeys.master_mute,
        &mut hotkeys.streamer_mode,
        &mut cfg.soundboard.stop_hotkey,
        &mut cfg.clips.save_hotkey,
        &mut cfg.clips.bookmark_hotkey,
    ]
    .into_iter()
    .chain(sounds)
    {
        if let Some(name) = parse_hotkey(shortcut).and_then(|(mods, vk)| hotkey_name(mods, vk)) {
            *shortcut = name;
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use audio_windows::record_key;
    use eframe::egui::{Event, PointerButton, Pos2, RawInput};

    const FIELD: Rect = Rect {
        min: pos2(20.0, 20.0),
        max: pos2(170.0, 44.0),
    };
    const CTRL: u32 = 0x11;
    const G: u32 = 'G' as u32;
    const ESCAPE: u32 = 0x1B;

    struct Screen {
        ctx: egui::Context,
        shortcut: String,
        shown: bool,
        changes: usize,
        listening: bool,
        text: String,
    }

    impl Screen {
        fn new(shortcut: &str) -> Self {
            let mut screen = Self {
                ctx: egui::Context::default(),
                shortcut: shortcut.into(),
                shown: true,
                changes: 0,
                listening: false,
                text: String::new(),
            };
            // egui only measures a new area the first time
            screen.frame(vec![], true);
            screen.frame(vec![], true);
            screen
        }

        fn frame(&mut self, events: Vec<Event>, in_front: bool) {
            self.listening = is_listening(in_front);
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0))),
                events,
                ..Default::default()
            };
            let out = self.ctx.run(input, |ctx| {
                egui::Area::new(Id::new("area"))
                    .fixed_pos(FIELD.min)
                    .show(ctx, |ui| {
                        if self.shown
                            && shortcut_field(ui, "field", &mut self.shortcut, FIELD.width())
                        {
                            self.changes += 1;
                        }
                    });
            });
            self.text = out
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                    _ => None,
                })
                .collect();
        }

        fn click(&mut self, pos: Pos2) {
            let button = |pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            self.frame(vec![Event::PointerMoved(pos)], true);
            self.frame(vec![button(true)], true);
            self.frame(vec![button(false)], true);
            self.frame(vec![], true);
        }

        fn press(&mut self, keys: &[u32]) {
            for vk in keys {
                assert!(record_key(*vk, true), "nobody listens to {vk:#x}");
                self.frame(vec![], true);
            }
            for vk in keys.iter().rev() {
                assert!(record_key(*vk, false));
            }
            self.frame(vec![], true);
        }
    }

    #[test]
    fn click_then_press_the_keys() {
        let mut screen = Screen::new("Ctrl+Alt+M");
        assert_eq!(screen.text, "Ctrl+Alt+M");
        assert!(!record_key(CTRL, true), "keys are left alone until a click");

        screen.click(FIELD.left_center() + vec2(20.0, 0.0));
        assert!(screen.listening);
        assert_eq!(screen.text, "Press the keys...");
        assert!(record_key(CTRL, true));
        screen.frame(vec![], true);
        assert_eq!(screen.text, "Ctrl+...");
        assert!(record_key(CTRL, false));
        assert_eq!(screen.shortcut, "Ctrl+Alt+M");

        screen.press(&[CTRL, G]);
        assert_eq!((screen.shortcut.as_str(), screen.changes), ("Ctrl+G", 1));
        screen.frame(vec![], true);
        assert!(!screen.listening);
        assert_eq!(screen.text, "Ctrl+G");
        assert!(!record_key(CTRL, true));
        assert_eq!(screen.changes, 1);
    }

    #[test]
    fn a_letter_alone_is_refused_and_says_why() {
        let mut screen = Screen::new("");
        assert_eq!(screen.text, "Not set");
        screen.click(FIELD.center());
        screen.press(&[G]);
        assert_eq!(screen.text, "Add Ctrl or Alt");
        assert!(screen.listening);
        assert_eq!((screen.shortcut.as_str(), screen.changes), ("", 0));
    }

    #[test]
    fn leaving_the_box_keeps_the_shortcut() {
        let leave: [fn(&mut Screen); 4] = [
            |s| s.press(&[ESCAPE]),
            |s| s.click(pos2(300.0, 150.0)),
            |s| s.frame(vec![], false),
            |s| {
                s.shown = false;
                s.frame(vec![], true);
            },
        ];
        for leave in leave {
            let mut screen = Screen::new("Ctrl+G");
            screen.click(FIELD.left_center() + vec2(20.0, 0.0));
            assert!(screen.listening);
            leave(&mut screen);
            screen.frame(vec![], true);
            assert!(!screen.listening);
            assert!(!record_key(CTRL, true));
            assert_eq!((screen.shortcut.as_str(), screen.changes), ("Ctrl+G", 0));
        }
    }

    #[test]
    fn the_cross_removes_the_shortcut() {
        let mut screen = Screen::new("Ctrl+G");
        screen.click(FIELD.right_center() - vec2(11.0, 0.0));
        assert_eq!((screen.shortcut.as_str(), screen.changes), ("", 1));
        assert!(!screen.listening);
        assert_eq!(screen.text, "Not set");
    }

    #[test]
    fn typed_shortcuts_are_written_the_way_the_boxes_do() {
        let mut cfg = JimpeeConfig::default();
        cfg.clips.save_hotkey = "crtl+g".into();
        cfg.hotkeys.mic_mute = "not a shortcut".into();
        cfg.soundboard.stop_hotkey = String::new();
        tidy_shortcuts(&mut cfg);
        assert_eq!(cfg.clips.save_hotkey, "Ctrl+G");
        assert_eq!(cfg.hotkeys.mic_mute, "not a shortcut");
        assert_eq!(cfg.soundboard.stop_hotkey, "");
        assert_eq!(cfg.hotkeys.master_mute, "Ctrl+Alt+Shift+M");
    }
}
