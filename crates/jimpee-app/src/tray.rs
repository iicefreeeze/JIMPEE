use crate::theme::generate_icon_rgba;
use muda::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    ToggleMicMute,
    ToggleMasterMute,
    ToggleStreamerMode,
    Quit,
}

#[derive(Debug, Clone)]
pub struct TrayActionIds {
    id_show: String,
    id_mic: String,
    id_master: String,
    id_streamer: String,
    id_quit: String,
}

impl TrayActionIds {
    /// Polls any pending tray icon clicks or context menu actions without blocking.
    /// Safe to call from the background tray wake worker even while the main window is hidden.
    pub fn poll_actions(&self) -> Vec<TrayAction> {
        let mut actions = Vec::new();

        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            match ev {
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
                | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } => {
                    actions.push(TrayAction::ShowWindow);
                }
                _ => {}
            }
        }

        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            let id = ev.id.0;
            if id == self.id_show {
                actions.push(TrayAction::ShowWindow);
            } else if id == self.id_mic {
                actions.push(TrayAction::ToggleMicMute);
            } else if id == self.id_master {
                actions.push(TrayAction::ToggleMasterMute);
            } else if id == self.id_streamer {
                actions.push(TrayAction::ToggleStreamerMode);
            } else if id == self.id_quit {
                actions.push(TrayAction::Quit);
            }
        }

        actions
    }
}

pub struct TrayController {
    _tray: Option<TrayIcon>,
    ids: TrayActionIds,
}

impl TrayController {
    pub fn new() -> Self {
        let menu = Menu::new();
        let show_item = MenuItem::new("Open JIMPEE Mixer", true, None);
        let mic_item = MenuItem::new("Toggle Mic Mute", true, None);
        let master_item = MenuItem::new("Toggle Master Mute", true, None);
        let streamer_item = MenuItem::new("Toggle Streamer Mode", true, None);
        let quit_item = MenuItem::new("Quit JIMPEE", true, None);

        let _ = menu.append(&show_item);
        let _ = menu.append(&mic_item);
        let _ = menu.append(&master_item);
        let _ = menu.append(&streamer_item);
        let _ = menu.append(&quit_item);

        let rgba = generate_icon_rgba(32);
        let icon = Icon::from_rgba(rgba, 32, 32).ok();

        let mut builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("JIMPEE — Click to open (Right-click for menu)");
        if let Some(ic) = icon {
            builder = builder.with_icon(ic);
        }

        let tray = builder.build().ok();
        if tray.is_none() {
            log::warn!("Could not create Windows System Tray icon");
        }

        let ids = TrayActionIds {
            id_show: show_item.id().0.clone(),
            id_mic: mic_item.id().0.clone(),
            id_master: master_item.id().0.clone(),
            id_streamer: streamer_item.id().0.clone(),
            id_quit: quit_item.id().0.clone(),
        };

        Self { _tray: tray, ids }
    }

    /// Clones the menu item IDs so the background wake worker can poll and react even while hidden.
    pub fn action_ids(&self) -> TrayActionIds {
        self.ids.clone()
    }

    /// Immediately removes the Windows System Tray icon (prevents ghost icons on exit).
    pub fn remove(&mut self) {
        self._tray = None;
    }

    /// Polls any pending tray icon clicks or context menu actions without blocking.
    pub fn poll_actions(&self) -> Vec<TrayAction> {
        self.ids.poll_actions()
    }
}
