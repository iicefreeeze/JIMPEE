//! Native Win32 window visibility, restore-from-tray, and single-instance wake helpers.
//!
//! On Windows, `winit`/`eframe` drops `WM_PAINT` redraw requests while a window is hidden
//! (`SW_HIDE` via `ViewportCommand::Visible(false)`). Calling `ShowWindowAsync(SW_SHOW)` +
//! `SetForegroundWindow` from the tray/wake worker restores the HWND natively at the OS level,
//! which immediately triggers `WM_SHOWWINDOW` + `WM_PAINT` and resumes `eframe::App::update()`.

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, BOOL, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE, HWND,
        LPARAM, WAIT_OBJECT_0, WPARAM,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, GetCurrentProcessId, OpenEventW, SetEvent, WaitForSingleObject,
        EVENT_MODIFY_STATE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, BringWindowToTop, EnumWindows, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, PostMessageW,
        SetForegroundWindow, SetWindowPos, ShowWindowAsync, ASFW_ANY, HWND_TOP, SWP_ASYNCWINDOWPOS,
        SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_RESTORE, SW_SHOW, WM_CLOSE, WM_NULL,
    };

    const WAKE_EVENT_NAME: &str = "Local\\JIMPEE_SingleInstance_Wake_v1";

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    struct EnumCtx {
        target_pid: u32,
        target_title: String,
        found_hwnd: isize,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut EnumCtx);
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != ctx.target_pid {
            return BOOL(1);
        }
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, &mut buf);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title == ctx.target_title {
                ctx.found_hwnd = hwnd.0 as isize;
                return BOOL(0); // stop enumeration
            }
        }
        BOOL(1)
    }

    /// Finds the current process's top-level HWND matching `title_exact` (even while hidden via `SW_HIDE`).
    pub fn find_process_main_hwnd(title_exact: &str) -> isize {
        unsafe {
            let mut ctx = EnumCtx {
                target_pid: GetCurrentProcessId(),
                target_title: title_exact.to_string(),
                found_hwnd: 0,
            };
            let _ = EnumWindows(Some(enum_proc), LPARAM((&mut ctx as *mut EnumCtx) as isize));
            ctx.found_hwnd
        }
    }

    /// Returns whether `hwnd` is a valid Win32 window and currently visible (`WS_VISIBLE`).
    pub fn is_window_visible(hwnd: isize) -> bool {
        if hwnd == 0 {
            return false;
        }
        unsafe {
            let h = HWND(hwnd as *mut _);
            IsWindow(h).as_bool() && IsWindowVisible(h).as_bool()
        }
    }

    /// Non-blocking restore & foreground bring-up safe to call from a background worker thread.
    pub fn restore_and_focus_window(hwnd: isize) -> bool {
        if hwnd == 0 {
            return false;
        }
        unsafe {
            let h = HWND(hwnd as *mut _);
            if !IsWindow(h).as_bool() {
                return false;
            }
            let _ = ShowWindowAsync(h, SW_SHOW);
            if IsIconic(h).as_bool() {
                let _ = ShowWindowAsync(h, SW_RESTORE);
            }
            let _ = SetWindowPos(
                h,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS,
            );
            let _ = BringWindowToTop(h);
            let _ = SetForegroundWindow(h);
            let _ = PostMessageW(h, WM_NULL, WPARAM(0), LPARAM(0));
            true
        }
    }

    /// Posts `WM_CLOSE` to `hwnd` so a hidden `winit` window wakes up and executes clean shutdown.
    pub fn post_close_window(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        unsafe {
            let h = HWND(hwnd as *mut _);
            if IsWindow(h).as_bool() {
                let _ = PostMessageW(h, WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Guard holding the primary instance's named auto-reset Win32 wake event.
    pub struct SingleInstanceGuard {
        handle: HANDLE,
    }

    // HANDLE is a kernel event object safe to wait on from a dedicated worker thread.
    unsafe impl Send for SingleInstanceGuard {}
    unsafe impl Sync for SingleInstanceGuard {}

    pub enum SingleInstanceStatus {
        /// We are the primary running instance; poll this guard to catch second-launch wake signals.
        Primary(SingleInstanceGuard),
        /// Another JIMPEE instance is already running and has just been signaled to show its window.
        SignaledExisting,
    }

    impl SingleInstanceGuard {
        /// Acquires the single-instance event or signals the already-running JIMPEE window to restore.
        pub fn acquire_or_signal() -> SingleInstanceStatus {
            Self::acquire_or_signal_named(WAKE_EVENT_NAME)
        }

        pub fn acquire_or_signal_named(event_name: &str) -> SingleInstanceStatus {
            let wide = to_wide(event_name);
            unsafe {
                match CreateEventW(None, false, false, PCWSTR(wide.as_ptr())) {
                    Ok(handle) if !handle.is_invalid() => {
                        if GetLastError() == ERROR_ALREADY_EXISTS {
                            // Grant foreground activation permission from this launching foreground
                            // process before waking the primary instance.
                            let _ = AllowSetForegroundWindow(ASFW_ANY);
                            let _ = SetEvent(handle);
                            let _ = CloseHandle(handle);
                            SingleInstanceStatus::SignaledExisting
                        } else {
                            SingleInstanceStatus::Primary(SingleInstanceGuard { handle })
                        }
                    }
                    Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                        // Event already exists with a higher-privilege (e.g. elevated Admin) DACL.
                        // Try signaling via minimal EVENT_MODIFY_STATE access; never launch a duplicate.
                        let _ = AllowSetForegroundWindow(ASFW_ANY);
                        if let Ok(handle) =
                            OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wide.as_ptr()))
                        {
                            let _ = SetEvent(handle);
                            let _ = CloseHandle(handle);
                        } else {
                            log::warn!(
                                "Existing JIMPEE instance detected with elevated permissions ({e}); refusing duplicate launch."
                            );
                        }
                        SingleInstanceStatus::SignaledExisting
                    }
                    Err(e) => {
                        log::warn!("CreateEventW({event_name}) failed unexpectedly: {e}");
                        SingleInstanceStatus::Primary(SingleInstanceGuard {
                            handle: HANDLE::default(),
                        })
                    }
                    Ok(_) => SingleInstanceStatus::Primary(SingleInstanceGuard {
                        handle: HANDLE::default(),
                    }),
                }
            }
        }

        /// Non-blocking poll: returns `true` once whenever a second instance asked us to show our window.
        pub fn poll_wake_signal(&self) -> bool {
            if self.handle.is_invalid() || self.handle.0.is_null() {
                return false;
            }
            unsafe { WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0 }
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            if !self.handle.is_invalid() && !self.handle.0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
                self.handle = HANDLE::default();
            }
        }
    }
}

#[cfg(not(windows))]
mod win {
    pub struct SingleInstanceGuard;
    pub enum SingleInstanceStatus {
        Primary(SingleInstanceGuard),
        SignaledExisting,
    }
    impl SingleInstanceGuard {
        pub fn acquire_or_signal() -> SingleInstanceStatus {
            SingleInstanceStatus::Primary(SingleInstanceGuard)
        }
        pub fn acquire_or_signal_named(_event_name: &str) -> SingleInstanceStatus {
            SingleInstanceStatus::Primary(SingleInstanceGuard)
        }
        pub fn poll_wake_signal(&self) -> bool {
            false
        }
    }
    pub fn find_process_main_hwnd(_title_exact: &str) -> isize {
        0
    }
    pub fn is_window_visible(_hwnd: isize) -> bool {
        true
    }
    pub fn restore_and_focus_window(_hwnd: isize) -> bool {
        false
    }
    pub fn post_close_window(_hwnd: isize) {}
}

pub use win::{
    find_process_main_hwnd, is_window_visible, post_close_window, restore_and_focus_window,
    SingleInstanceGuard, SingleInstanceStatus,
};
