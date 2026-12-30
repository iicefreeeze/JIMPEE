//! Which screen Instant Replay films.

/// A screen as Windows names it (`HMONITOR`); 0 when unknown.
pub type MonitorId = isize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    pub monitor: MonitorId,
    /// In real pixels, whatever the display scaling
    pub width: u32,
    pub height: u32,
    /// Its number on the graphics card FFmpeg captures from unless told otherwise; `None` when it is
    /// plugged into another card
    pub output: Option<u32>,
}

impl Screen {
    /// This screen, or the main one when it is gone.
    pub fn find(monitor: MonitorId) -> Self {
        #[cfg(windows)]
        if let Some(screen) = win::describe(monitor).or_else(|| win::describe(primary_monitor())) {
            return screen;
        }
        #[cfg(not(windows))]
        let _ = monitor;
        Self {
            monitor: 0,
            width: 1920,
            height: 1080,
            output: Some(0),
        }
    }
}

pub fn primary_monitor() -> MonitorId {
    #[cfg(windows)]
    {
        win::primary()
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// The size of a screen's current mode, or of the place it takes on the desktop
/// (`left, top, right, bottom`) when the driver does not give the mode.
#[cfg_attr(not(windows), allow(dead_code))]
fn size(mode: (u32, u32), place: (i32, i32, i32, i32)) -> (u32, u32) {
    if mode.0 >= 2 && mode.1 >= 2 {
        mode
    } else {
        (place.0.abs_diff(place.2), place.1.abs_diff(place.3))
    }
}

#[cfg(windows)]
mod win {
    use super::{size, MonitorId, Screen};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{BOOL, LPARAM, POINT, RECT};
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromPoint, DEVMODEW,
        ENUM_CURRENT_SETTINGS, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
        MONITOR_DEFAULTTOPRIMARY,
    };

    pub fn primary() -> MonitorId {
        unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }.0 as MonitorId
    }

    /// Whether this screen is still there. `GetMonitorInfoW` can't tell: it may answer with
    /// another screen for the handle of one that is gone.
    fn is_connected(monitor: HMONITOR) -> bool {
        unsafe extern "system" fn look(
            monitor: HMONITOR,
            _: HDC,
            _: *mut RECT,
            search: LPARAM,
        ) -> BOOL {
            // SAFETY: `search` is the tuple below, which outlives the enumeration.
            let (wanted, found) = &mut *(search.0 as *mut (HMONITOR, bool));
            *found |= monitor == *wanted;
            true.into()
        }
        let mut search = (monitor, false);
        unsafe {
            let search = LPARAM(&mut search as *mut (HMONITOR, bool) as isize);
            let _ = EnumDisplayMonitors(None, None, Some(look), search);
        }
        search.1
    }

    pub fn describe(monitor: MonitorId) -> Option<Screen> {
        let handle = HMONITOR(monitor as *mut _);
        if !is_connected(handle) {
            return None;
        }
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: both structures say their size, and the name is a string that Windows ended.
        unsafe {
            let info = &mut info as *mut MONITORINFOEXW as *mut MONITORINFO;
            if !GetMonitorInfoW(handle, info).as_bool() {
                return None;
            }
        }
        unsafe {
            let name = PCWSTR(info.szDevice.as_ptr());
            let _ = EnumDisplaySettingsW(name, ENUM_CURRENT_SETTINGS, &mut mode);
        }
        let place = info.monitorInfo.rcMonitor;
        let (width, height) = size(
            (mode.dmPelsWidth, mode.dmPelsHeight),
            (place.left, place.top, place.right, place.bottom),
        );
        Some(Screen {
            monitor,
            width,
            height,
            output: output_number(handle),
        })
    }

    /// FFmpeg creates its device on the first graphics card, then counts that card's outputs.
    fn output_number(monitor: HMONITOR) -> Option<u32> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
            let card = factory.EnumAdapters1(0).ok()?;
            (0..)
                .map_while(|n| Some((n, card.EnumOutputs(n).ok()?)))
                .find(|(_, output)| output.GetDesc().is_ok_and(|desc| desc.Monitor == monitor))
                .map(|(n, _)| n)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screen_without_a_known_mode_is_measured_by_its_place() {
        let place = (1204, 0, 2804, 900);
        assert_eq!(size((2560, 1440), place), (2560, 1440));
        assert_eq!(size((0, 0), place), (1600, 900));
        assert_eq!(size((0, 0), (-1920, -200, 0, 880)), (1920, 1080));
    }

    #[cfg(windows)]
    #[test]
    fn main_screen_is_found_with_its_size_and_number() {
        let main = primary_monitor();
        assert_ne!(main, 0);
        let screen = Screen::find(main);
        assert_eq!(screen.monitor, main);
        assert!(screen.width >= 320 && screen.height >= 200, "{screen:?}");
        // A screen that was unplugged
        assert_eq!(Screen::find(0x7FFF_0001), screen);
    }
}
